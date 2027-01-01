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

//! Schema diff engine: given a target SchemaDescriptor and the live database
//! state (introspected via pg_catalog), produce ordered DDL SQL statements
//! to bring the database in sync with the target.
//!
//! Used by `pylon migration watch` (apply directly) and `pylon migration create`
//! (render as a migration file body). Pure computation — no I/O.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::schema::{SchemaDescriptor, SearchBackend, TypeDescriptor};

pub mod dump;
pub mod indexes;

pub use dump::{DbDump, diff_dumps};
pub use indexes::{
    DeferredIndex, changed_deferred_indexes, changed_index_backfill_ops, deferred_indexes, index_amendment_ops,
    index_backfill_sql,
};
pub(crate) use indexes::{exclusive_index_name, pointer_unique_index_name};
use indexes::{junction_target_index_name, search_index_name, tsvector_expr, vector_index_name};

// ── Live database state ────────────────────────────────────────────────────────

/// Snapshot of the live PostgreSQL database, built by Python from pg_catalog queries.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DbState {
    /// User-managed schema names (excludes _pylon, public, pg_* etc.).
    #[serde(default)]
    pub schemas: Vec<String>,
    #[serde(default)]
    pub tables: Vec<DbTable>,
    #[serde(default)]
    pub enums: Vec<DbEnum>,
    #[serde(default)]
    pub domains: Vec<DbDomain>,
    /// Composite types — the types tuples compile to (see
    /// `schema::tuple_type`). Only the ones a module's schema holds; a
    /// table's own row type is not one of these.
    #[serde(default)]
    pub composites: Vec<DbComposite>,
    #[serde(default)]
    pub sequences: Vec<DbSequence>,
    #[serde(default)]
    pub views: Vec<DbView>,
    #[serde(default)]
    pub functions: Vec<DbFunction>,
    /// Installed Postgres extension names (e.g. `vector`) — used to decide
    /// whether a `CREATE EXTENSION` needs to be added to a migration; see
    /// `required_extensions`/`missing_extension_ddl`.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// The function each trigger executes. Empty in a baseline recorded
    /// before this was tracked; `fill_trigger_functions` derives it then.
    #[serde(default)]
    pub trigger_functions: Vec<DbTriggerFunction>,
    /// Trigger functions in a module's schema that no trigger runs. Only a
    /// live database can say; a recorded baseline leaves this empty.
    #[serde(default)]
    pub orphaned_trigger_functions: Vec<DbFunctionName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DbFunctionName {
    pub schema: String,
    pub name: String,
}

/// Which function a trigger executes. The function need not live beside the
/// trigger's table: an interface-link trigger sits on the implementor's table
/// while its function lives in the referencing type's module, and a table
/// moved with `SET SCHEMA` takes its triggers along but leaves their
/// functions where they were.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DbTriggerFunction {
    /// The module of the trigger's table.
    pub schema: String,
    pub table: String,
    pub trigger: String,
    /// The module of the function, `_pylon` included.
    pub function_schema: String,
    pub function: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbTable {
    pub schema: String,
    pub name: String,
    pub columns: Vec<DbColumn>,
    pub foreign_keys: Vec<DbForeignKey>,
    pub indexes: Vec<DbIndex>,
    pub checks: Vec<DbCheck>,
    #[serde(default)]
    pub triggers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbColumn {
    pub name: String,
    pub pg_type: String,
    pub nullable: bool,
    pub is_generated: bool,
    #[serde(default)]
    pub column_default: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbForeignKey {
    pub constraint_name: String,
    pub local_column: String,
    pub ref_schema: String,
    pub ref_table: String,
}

/// Postgres refuses an identifier over 63 bytes, and a composite exclusive on
/// a long type name easily passes that. Keep the readable head and settle the
/// tail with a hash, so the name stays stable across runs.
fn capped_index_name(name: String) -> String {
    const MAX: usize = 63;
    if name.len() <= MAX {
        return name;
    }
    let hash = crate::export::fnv(&[&name]);
    let head: String = name.chars().take(MAX - 9).collect();
    format!("{head}_{}", &hash[..8])
}

/// The column a pointer is stored in: a link keeps its key in `{name}_id`,
/// a property in a column of its own name.
fn pointer_column(td: &TypeDescriptor, pointer: &str) -> String {
    if td.links.iter().any(|l| l.name == pointer && !l.is_junction_backed()) {
        format!("{pointer}_id")
    } else {
        pointer.to_string()
    }
}

/// Whether a pointer reaches this type from an interface it implements. Such a
/// pointer is flattened onto every implementor, so uniqueness declared on it
/// has to hold across all of their tables at once -- not per table.
fn inherited_from_an_interface(schema: &SchemaDescriptor, td: &TypeDescriptor, pointer: &str) -> bool {
    td.interfaces.iter().any(|iface| {
        schema
            .types
            .iter()
            .filter(|t| format!("{}::{}", t.module, t.name) == *iface)
            .any(|t| {
                t.properties.iter().any(|p| p.name == pointer)
                    || t.links.iter().any(|l| l.name == pointer)
                    || t.multilinks.iter().any(|ml| ml.name == pointer)
            })
    })
}

/// Whether an exclusive multi-link's or junction-backed link's junction table
/// gets a unique index on `target`. Not when the link comes from an
/// interface: its exclusivity spans every implementor's junction, which the
/// shared constraint triggers enforce instead.
fn junction_is_unique_on_target(schema: &SchemaDescriptor, td: &TypeDescriptor, link: &str, exclusive: bool) -> bool {
    exclusive && !inherited_from_an_interface(schema, td, link)
}

/// One unique index over a single pointer's column.
struct SinglePointerUnique {
    table: String,
    name: String,
    column: String,
}

/// Every single-pointer unique index the schema implies for `td`: an
/// exclusive property's or column-backed link's on the type's own table, and
/// an exclusive junction's on its `target`. One that comes from an interface
/// has none — a per-table index would only enforce it within one implementor,
/// and the shared constraint triggers `interface_exclusive_trigger_infos`
/// emits carry it instead.
fn single_pointer_unique_indexes(schema: &SchemaDescriptor, td: &TypeDescriptor) -> Vec<SinglePointerUnique> {
    let on_table = |column: String| SinglePointerUnique {
        table: td.table.clone(),
        name: indexes::pointer_unique_index_name(&td.table, &column),
        column,
    };
    let mut out: Vec<SinglePointerUnique> = td
        .properties
        .iter()
        .filter(|p| p.is_exclusive && !p.is_pk && !inherited_from_an_interface(schema, td, &p.name))
        .map(|p| on_table(p.name.clone()))
        .collect();
    out.extend(
        td.links
            .iter()
            .filter(|l| l.is_exclusive && !l.is_junction_backed() && !inherited_from_an_interface(schema, td, &l.name))
            .map(|l| on_table(format!("{}_id", l.name))),
    );
    let junctions = td.multilinks.iter().map(|ml| (&ml.name, ml.is_exclusive)).chain(
        td.links
            .iter()
            .filter(|l| l.is_junction_backed())
            .map(|l| (&l.name, l.is_exclusive)),
    );
    for (link, exclusive) in junctions {
        if junction_is_unique_on_target(schema, td, link, exclusive) {
            let table = format!("{}.{}", td.table, link);
            out.push(SinglePointerUnique {
                name: junction_target_index_name(&table),
                table,
                column: "target".to_string(),
            });
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbIndex {
    pub name: String,
    pub is_unique: bool,
    pub method: String,
    /// The columns the index is keyed on, in order. Postgres auto-names an
    /// index created without one, so a name is no basis for deciding whether
    /// the database already has what the schema asks for -- the columns are.
    /// Empty for an index over an expression, which is matched by name.
    #[serde(default)]
    pub columns: Vec<String>,
    /// The `WHERE` of a partial index, already compiled to SQL. An exclusive
    /// declared `unless=` covers only the rows the condition excludes, and an
    /// index built without it would refuse rows the constraint allows.
    #[serde(default)]
    pub predicate: Option<String>,
    /// The whole `(...)` key as SQL, for an index whose key is not a plain
    /// column list -- a computed pointer, or an expression index. `columns`
    /// stays empty then, and this is what decides whether it already exists.
    #[serde(default)]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbCheck {
    pub constraint_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbEnum {
    pub schema: String,
    pub name: String,
    pub members: Vec<String>,
}

/// A composite type as the database has it. `attributes` is in attribute
/// order, which is part of the type's identity: a tuple's members are read
/// by position, so two types with the same attributes in a different order
/// are not the same type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbComposite {
    /// The Pylon *module*, not the Postgres schema — `default` where the
    /// database says `public`, matching `DbEnum`/`DbDomain`.
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub attributes: Vec<DbCompositeAttr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbCompositeAttr {
    pub name: String,
    /// PostgreSQL's own `format_type` spelling, e.g. `numeric`,
    /// `"geo"."Point_t"[]`.
    pub pg_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbDomain {
    pub schema: String,
    pub name: String,
    /// Names of the CHECK constraints the domain carries.
    #[serde(default)]
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbSequence {
    pub schema: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbView {
    pub schema: String,
    pub name: String,
    /// SHA-256 (first 16 hex chars) of the rendered DDL — detects definition changes.
    pub body_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbFunction {
    pub schema: String,
    pub name: String,
    /// SHA-256 (first 16 hex chars) of the rendered DDL — detects body changes.
    pub body_hash: String,
}

// ── Schema → DbState projection ────────────────────────────────────────────────

/// Convert a compiled `SchemaDescriptor` into the equivalent `DbState` snapshot.
///
/// This produces exactly what `introspect_db_state` would return after the schema
/// is fully applied — used to persist a baseline alongside each migration record
/// so that subsequent `pylon migration create` calls can diff without introspecting
/// the live database.
pub fn schema_to_db_state(schema: &SchemaDescriptor) -> DbState {
    use std::collections::BTreeSet;

    let type_map: HashMap<String, (&str, &str)> = schema
        .types
        .iter()
        .map(|t| {
            (
                format!("{}::{}", t.module, t.name),
                (t.module.as_str(), t.table.as_str()),
            )
        })
        .collect();

    // Collect all module names that contribute a Postgres schema.
    let mut schema_set: BTreeSet<String> = BTreeSet::new();
    for t in &schema.types {
        schema_set.insert(t.module.clone());
    }
    for e in &schema.enums {
        schema_set.insert(e.module.clone());
    }
    for s in &schema.scalars {
        schema_set.insert(s.module.clone());
    }
    for nt in &schema.named_tuples {
        schema_set.insert(nt.module.clone());
    }

    let schemas: Vec<String> = schema_set.into_iter().collect();

    // Enums
    let enums: Vec<DbEnum> = schema
        .enums
        .iter()
        .map(|e| DbEnum {
            schema: e.module.clone(),
            name: e.name.clone(),
            members: e.members.clone(),
        })
        .collect();

    // Composite types (the types tuples compile to). A cycle among named
    // tuples has no composite type at all, and is reported where the DDL is
    // emitted rather than silently turning into a diff that drops things.
    let composites: Vec<DbComposite> = target_tuple_types(schema)
        .into_iter()
        .map(|t| DbComposite {
            schema: t.module,
            name: t.name,
            attributes: t
                .attributes
                .into_iter()
                .map(|a| DbCompositeAttr {
                    name: a.name,
                    pg_type: a.pg_type,
                })
                .collect(),
        })
        .collect();

    // Domains (custom scalars)
    let domains: Vec<DbDomain> = schema
        .scalars
        .iter()
        .map(|s| DbDomain {
            schema: s.module.clone(),
            name: s.name.clone(),
            checks: crate::export::scalar_check_constraints(schema)
                .into_iter()
                .filter(|(module, name, _, _)| *module == s.module && *name == s.name)
                .map(|(_, _, cname, _)| cname)
                .collect(),
        })
        .collect();

    // Sequences (sequence scalars only)
    let sequences: Vec<DbSequence> = schema
        .scalars
        .iter()
        .filter(|s| s.is_sequence)
        .map(|s| DbSequence {
            schema: s.module.clone(),
            name: format!("{}_seq", s.name),
        })
        .collect();

    let expected_trigger_names = expected_triggers(schema, &type_map);
    let mut expected_checks: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (module, table, cname, _) in crate::export::check_constraints(schema).unwrap_or_default() {
        expected_checks.entry((module, table)).or_default().push(cname);
    }
    let mut tables: Vec<DbTable> = Vec::new();

    for td in &schema.types {
        if td.abstract_ || td.junction {
            continue;
        }

        // Columns: properties + link FK stubs + vector/search generated columns
        let mut columns: Vec<DbColumn> = Vec::new();
        for p in &td.properties {
            columns.push(DbColumn {
                name: p.name.clone(),
                pg_type: col_type_str(p, &td.module),
                nullable: p.nullable,
                is_generated: false,
                column_default: resolve_default(p, schema),
            });
        }
        for l in &td.links {
            // A junction-backed link has no `{name}_id` column — it's
            // stored via a junction table instead (below), same as a
            // multi-link.
            if l.is_junction_backed() {
                continue;
            }
            columns.push(DbColumn {
                name: format!("{}_id", l.name),
                pg_type: "uuid".to_string(),
                nullable: l.nullable,
                is_generated: false,
                column_default: resolve_link_default(l, schema),
            });
        }
        // Generated columns for vector indexes
        for vi in &td.vector_indexes {
            let col = vi.column_name();
            if !columns.iter().any(|c| c.name == col) {
                columns.push(DbColumn {
                    name: col,
                    pg_type: format!("vector({})", vi.dimensions),
                    nullable: true,
                    is_generated: false,
                    column_default: None,
                });
            }
        }
        // Generated columns for search indexes (tsvector)
        for si in &td.search_indexes {
            if si.backend != SearchBackend::Postgres {
                continue;
            }
            let col = si.column_name();
            if !columns.iter().any(|c| c.name == col) {
                columns.push(DbColumn {
                    name: col,
                    pg_type: "tsvector".to_string(),
                    nullable: true,
                    is_generated: true,
                    column_default: None,
                });
            }
        }

        // FK constraints: one per single link
        let mut foreign_keys: Vec<DbForeignKey> = Vec::new();
        for l in &td.links {
            if l.is_junction_backed() {
                continue;
            }
            let cname = format!("{}_{}_fkey", td.table, l.name);
            if let Some((tgt_schema, tgt_table)) = type_map.get(&l.target) {
                foreign_keys.push(DbForeignKey {
                    constraint_name: cname,
                    local_column: format!("{}_id", l.name),
                    ref_schema: tgt_schema.to_string(),
                    ref_table: tgt_table.to_string(),
                });
            }
        }

        // Unique indexes from exclusive properties and links (Postgres auto-names them).
        let mut indexes: Vec<DbIndex> = single_pointer_unique_indexes(schema, td)
            .into_iter()
            .filter(|u| u.table == td.table)
            .map(|u| DbIndex {
                name: u.name,
                is_unique: true,
                method: "btree".to_string(),
                columns: vec![u.column],
                predicate: None,
                key: None,
            })
            .collect();
        for (i, constraint) in td.constraints.iter().enumerate() {
            use crate::schema::TypeConstraint;
            if let TypeConstraint::Exclusive {
                pointers: fields,
                unless,
            } = constraint
            {
                // The predicate is built by the same helper the export uses,
                // so the `WHERE NOT (…)` a fresh install gives this index and
                // the one a migration gives it are the same string rather
                // than two readings of the same declaration.
                let Ok((_, predicate)) =
                    crate::export::exclusive_body_and_predicate(td, fields, unless.as_deref(), schema)
                else {
                    continue;
                };
                indexes.push(DbIndex {
                    name: exclusive_index_name(&td.table, fields, i),
                    is_unique: true,
                    method: "btree".to_string(),
                    columns: fields.iter().map(|f| pointer_column(td, f)).collect(),
                    predicate: (!predicate.is_empty()).then_some(predicate),
                    key: None,
                });
            }
        }
        // Plain indexes. Unlike the exclusives above these do *not* mirror a
        // Postgres auto-name: the create pass names each one explicitly, so
        // `plain_index_name` is the name, and the drop pass keys off it.
        for (i, idx) in td.indexes.iter().enumerate() {
            let name = indexes::plain_index_name(&td.table, idx, i);
            // The key is built by the same helper the export uses, so a
            // pointer that is a link or a computed lands on the same SQL in
            // both paths rather than only in one.
            let Ok((body, predicate)) = crate::export::index_body_and_predicate(
                td,
                &idx.pointers,
                idx.expression.as_deref(),
                idx.unless.as_deref(),
                schema,
            ) else {
                continue;
            };
            indexes.push(DbIndex {
                name,
                is_unique: idx.unique,
                method: "btree".to_string(),
                columns: vec![],
                key: Some(body),
                predicate: (!predicate.is_empty()).then_some(predicate),
            });
        }
        // Vector HNSW indexes
        for vi in &td.vector_indexes {
            let idx_name = vector_index_name(&td.table, vi.index_name.as_deref());
            indexes.push(DbIndex {
                name: idx_name,
                is_unique: false,
                method: "hnsw".to_string(),
                columns: vec![],
                predicate: None,
                key: None,
            });
        }
        // Search GIN indexes
        for si in &td.search_indexes {
            if si.backend != SearchBackend::Postgres {
                continue;
            }
            let idx_name = search_index_name(&td.table, si.index_name.as_deref());
            indexes.push(DbIndex {
                name: idx_name,
                is_unique: false,
                method: "gin".to_string(),
                columns: vec![],
                predicate: None,
                key: None,
            });
        }

        // CHECK constraints, named exactly as `export::check_constraints` names
        // them — an approximation here would never match what was emitted, so
        // every diff would try to add them again.
        let checks: Vec<DbCheck> = expected_checks
            .get(&(td.module.clone(), td.table.clone()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|constraint_name| DbCheck { constraint_name })
            .collect();

        let triggers: Vec<String> = expected_trigger_names
            .get(&(td.module.clone(), td.table.clone()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        tables.push(DbTable {
            schema: td.module.clone(),
            name: td.table.clone(),
            columns,
            foreign_keys,
            indexes,
            checks,
            triggers,
        });

        // Junction tables for multi-links
        for ml in &td.multilinks {
            tables.push(build_junction_db_table(
                schema,
                &type_map,
                td,
                &ml.name,
                &ml.target,
                ml.through.as_deref(),
                ml.is_exclusive,
                &expected_trigger_names,
            ));
        }
        // Junction tables for junction-backed single links — same shape
        // (source/target + through columns); cardinality is enforced via
        // an inline PRIMARY KEY table constraint the diff engine doesn't
        // track as a separate index (mirroring how a plain multi-link's own
        // inline `PRIMARY KEY (source, target)` isn't tracked as an index
        // here either).
        for l in &td.links {
            if !l.is_junction_backed() {
                continue;
            }
            tables.push(build_junction_db_table(
                schema,
                &type_map,
                td,
                &l.name,
                &l.target,
                l.through.as_deref(),
                l.is_exclusive,
                &expected_trigger_names,
            ));
        }
    }

    // Views (interface types), both the object views and the per-multi-link
    // junction views. Leaving the junction ones out here made them absent from
    // the recorded state, so every subsequent `migration create` believed they
    // were missing and re-emitted all of them.
    let views: Vec<DbView> = crate::export::interface_view_ddl_with_names(schema)
        .into_iter()
        .chain(crate::export::interface_junction_view_ddl_with_names(schema))
        .map(|(module, name, ddl)| DbView {
            schema: module,
            name,
            body_hash: ddl_hash(&ddl),
        })
        .collect();

    // User-defined functions
    let functions: Vec<DbFunction> = crate::export::function_ddl_with_names(schema)
        .unwrap_or_default()
        .into_iter()
        .map(|(module, name, ddl)| DbFunction {
            schema: module,
            name,
            body_hash: ddl_hash(&ddl),
        })
        .collect();

    let extensions: Vec<String> = required_extensions(schema).iter().map(|s| s.to_string()).collect();

    // A link into a polymorphic type has no foreign key; its triggers stand in.
    let polymorphic_tables: HashSet<(&str, &str)> = {
        let polymorphic = crate::export::polymorphic_types(schema);
        schema
            .types
            .iter()
            .filter(|t| polymorphic.contains(&format!("{}::{}", t.module, t.name)))
            .map(|t| (t.module.as_str(), t.table.as_str()))
            .collect()
    };
    for table in &mut tables {
        table.foreign_keys.retain(|fk| {
            fk.local_column == "source"
                || !polymorphic_tables.contains(&(fk.ref_schema.as_str(), fk.ref_table.as_str()))
        });
    }

    DbState {
        schemas,
        tables,
        enums,
        domains,
        composites,
        sequences,
        views,
        functions,
        extensions,
        trigger_functions: expected_trigger_functions(schema, &type_map),
        orphaned_trigger_functions: Vec::new(),
    }
}

/// The function every generated trigger of `schema` executes, read off the
/// trigger's own `EXECUTE FUNCTION` clause. The cache-invalidation trigger is
/// left out: its function is installed once in `_pylon` and never moves.
pub fn expected_trigger_functions(
    schema: &SchemaDescriptor,
    type_map: &HashMap<String, (&str, &str)>,
) -> Vec<DbTriggerFunction> {
    let mut out: Vec<DbTriggerFunction> = Vec::new();
    for info in crate::export::interface_exclusive_trigger_infos(schema) {
        for trigger in [&info.ins_trigger_name, &info.upd_trigger_name] {
            out.push(DbTriggerFunction {
                schema: info.impl_module.clone(),
                table: info.impl_table.clone(),
                trigger: trigger.clone(),
                function_schema: info.fn_module.clone(),
                function: info.fn_name.clone(),
            });
        }
    }
    let infos = crate::export::deletion_policy_trigger_infos(schema, type_map)
        .into_iter()
        .chain(crate::export::signal_trigger_infos(schema))
        .chain(crate::export::user_trigger_infos(schema).unwrap_or_default());
    for info in infos {
        if let Some((function_schema, function)) = executed_function(&info.ddl) {
            out.push(DbTriggerFunction {
                schema: info.table_module,
                table: info.table_name,
                trigger: info.trigger_name,
                function_schema,
                function,
            });
        }
    }
    out
}

/// The `(module, name)` a `CREATE TRIGGER ... EXECUTE FUNCTION "s"."f"()`
/// statement runs.
fn executed_function(ddl: &str) -> Option<(String, String)> {
    const KEYWORD: &str = "EXECUTE FUNCTION ";
    let rest = &ddl[ddl.find(KEYWORD)? + KEYWORD.len()..];
    let (schema, rest) = take_ident(rest)?;
    let (name, _) = take_ident(rest.strip_prefix('.')?)?;
    let module = if schema == "public" {
        "default".to_string()
    } else {
        schema
    };
    Some((module, name))
}

/// One SQL identifier off the front of `s`, quoted (`""` escapes) or bare.
fn take_ident(s: &str) -> Option<(String, &str)> {
    if let Some(quoted) = s.strip_prefix('"') {
        let mut ident = String::new();
        let mut chars = quoted.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c != '"' {
                ident.push(c);
            } else if matches!(chars.peek(), Some((_, '"'))) {
                ident.push('"');
                chars.next();
            } else {
                return Some((ident, &quoted[i + 1..]));
            }
        }
        None
    } else {
        let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(s.len());
        (end > 0).then(|| (s[..end].to_string(), &s[end..]))
    }
}

/// Derive `trigger_functions` from the schema a baseline was recorded for,
/// when the baseline predates their being tracked.
pub fn fill_trigger_functions(state: &mut DbState, schema: &SchemaDescriptor) {
    if !state.trigger_functions.is_empty() {
        return;
    }
    let type_map: HashMap<String, (&str, &str)> = schema
        .types
        .iter()
        .map(|t| {
            (
                format!("{}::{}", t.module, t.name),
                (t.module.as_str(), t.table.as_str()),
            )
        })
        .collect();
    state.trigger_functions = expected_trigger_functions(schema, &type_map);
}

/// The composite types a target schema needs, or none at all when they
/// cannot be worked out (a named tuple that contains itself). The diff's job
/// is to describe a reachable database, and a schema that has no valid DDL
/// has no database to describe — `export::emit_tuple_types` reports the
/// cycle itself, with the name of the tuple it runs through.
fn target_tuple_types(schema: &SchemaDescriptor) -> Vec<crate::schema::tuple_type::TupleType> {
    crate::schema::tuple_type::collect(schema).unwrap_or_default()
}

/// Postgres extensions `target` needs in order for its own DDL to apply
/// cleanly — currently just `vector` (pgvector), needed the moment any
/// type declares a vector index. Extending this to a future
/// extension-dependent feature is just adding another check here; the
/// caller-facing surface (`missing_extension_ddl`) doesn't change.
pub fn required_extensions(target: &SchemaDescriptor) -> Vec<&'static str> {
    let mut out = Vec::new();
    if target.types.iter().any(|t| !t.vector_indexes.is_empty()) {
        out.push("vector");
    }
    if target.types.iter().any(|t| t.partition.is_some()) {
        out.push("pg_partman");
    }
    out
}

/// `CREATE EXTENSION IF NOT EXISTS` statements for every extension
/// `target` requires that isn't already present in `current` — meant to be
/// prepended to an assembled migration/`watch` sync unconditionally,
/// outside the interactive per-step confirmation flow: enabling a
/// required extension isn't a design decision to confirm or reject, it's
/// a hard prerequisite the rest of the DDL can't succeed without.
pub fn missing_extension_ddl(target: &SchemaDescriptor, current: &DbState) -> Vec<String> {
    required_extensions(target)
        .into_iter()
        .filter(|ext| !current.extensions.iter().any(|e| e == ext))
        .map(|ext| format!("CREATE EXTENSION IF NOT EXISTS \"{ext}\";"))
        .collect()
}

/// Builds the expected `DbTable` for one junction table — shared by a
/// multi-link and a junction-backed single link, since both store
/// (source, target, through-type properties) identically; only the
/// caller-supplied `PRIMARY KEY` (not tracked here as a separate index — see
/// `schema_to_db_state`) differs between the two. An exclusive one is also
/// unique on `target`.
#[allow(clippy::too_many_arguments)]
fn build_junction_db_table(
    schema: &SchemaDescriptor,
    type_map: &HashMap<String, (&str, &str)>,
    td: &TypeDescriptor,
    name: &str,
    target: &str,
    through: Option<&str>,
    exclusive: bool,
    expected_trigger_names: &HashMap<(String, String), HashSet<String>>,
) -> DbTable {
    let jt_name = format!("{}.{}", td.table, name);
    let mut jt_columns = vec![
        DbColumn {
            name: "source".to_string(),
            pg_type: "uuid".to_string(),
            nullable: false,
            is_generated: false,
            column_default: None,
        },
        DbColumn {
            name: "target".to_string(),
            pg_type: "uuid".to_string(),
            nullable: false,
            is_generated: false,
            column_default: None,
        },
    ];

    // Extra columns from the through junction type
    if let Some(through_qname) = through
        && let Some(through_td) = schema
            .types
            .iter()
            .find(|t| format!("{}::{}", t.module, t.name) == *through_qname && t.junction)
    {
        for p in &through_td.properties {
            if p.name == "id" {
                continue;
            }
            let pg_type = col_type_str(p, &through_td.module);
            jt_columns.push(DbColumn {
                name: p.name.clone(),
                pg_type,
                nullable: p.nullable,
                is_generated: false,
                column_default: p.default_sql.clone(),
            });
        }
    }

    let mut jt_fks = Vec::new();
    let src_fk_name = format!("{}_{}_source_fkey", td.table, name);
    jt_fks.push(DbForeignKey {
        constraint_name: src_fk_name,
        local_column: "source".to_string(),
        ref_schema: td.module.clone(),
        ref_table: td.table.clone(),
    });
    if let Some((tgt_schema, tgt_table)) = type_map.get(target) {
        let tgt_fk_name = format!("{}_{}_target_fkey", td.table, name);
        jt_fks.push(DbForeignKey {
            constraint_name: tgt_fk_name,
            local_column: "target".to_string(),
            ref_schema: tgt_schema.to_string(),
            ref_table: tgt_table.to_string(),
        });
    }

    let mut indexes = Vec::new();
    if junction_is_unique_on_target(schema, td, name, exclusive) {
        indexes.push(DbIndex {
            name: junction_target_index_name(&jt_name),
            is_unique: true,
            method: "btree".to_string(),
            columns: vec!["target".to_string()],
            predicate: None,
            key: None,
        });
    }

    let triggers: Vec<String> = expected_trigger_names
        .get(&(td.module.clone(), jt_name.clone()))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();

    DbTable {
        schema: td.module.clone(),
        name: jt_name,
        columns: jt_columns,
        foreign_keys: jt_fks,
        indexes,
        checks: vec![],
        triggers,
    }
}

fn ddl_hash(ddl: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(ddl.as_bytes());
    hex::encode(&digest[..8])
}

/// Serialize a `DbState` to a JSON string for storage in `_pylon."Migrations".db_state`.
pub fn db_state_to_json(state: &DbState) -> String {
    serde_json::to_string(state).expect("DbState serialization is infallible")
}

/// Deserialize a `DbState` from the JSON stored in `_pylon."Migrations".db_state`.
pub fn db_state_from_json(json: &str) -> Result<DbState, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

impl DbState {
    /// Add a constraint trigger name to an existing table entry.
    pub fn add_trigger(&mut self, module: &str, table: &str, trigger_name: &str) {
        if let Some(t) = self.tables.iter_mut().find(|t| t.schema == module && t.name == table) {
            t.triggers.push(trigger_name.to_string());
        }
    }

    /// Add a CHECK constraint name to an existing table entry.
    pub fn add_check(&mut self, module: &str, table: &str, constraint_name: &str) {
        if let Some(t) = self.tables.iter_mut().find(|t| t.schema == module && t.name == table) {
            t.checks.push(DbCheck {
                constraint_name: constraint_name.to_string(),
            });
        }
    }
}

/// Every trigger name a table (or its junction tables) should have once
/// `schema` is fully applied — constraint triggers for interface-exclusive
/// enforcement, deletion-policy triggers, `@pylon.signal` capture triggers,
/// user-declared schema `Trigger`s, and the unconditional cache-invalidation
/// trigger.
///
/// Shared by the diff engine's own add/drop decisions (`diff_inner`'s
/// trigger phase) and `schema_to_db_state`'s baseline snapshot — both need
/// the exact same "what should be there" answer. Having two separate,
/// independently-maintained copies of this logic is exactly how they
/// drifted apart before: cache-invalidate and `@pylon.signal` triggers were
/// only ever recognized by the diff engine's own live-comparison path, so
/// `schema_to_db_state`'s snapshot never listed them as already
/// present — making `migration create` propose recreating every single
/// one of them, forever, even with zero schema changes (confirmed live
/// against the demo project).
/// True when a junction type's physical table belongs to a link declared on an
/// interface.
///
/// A junction type's own `table` is the join table of the link that references
/// it (`"Account.notifications"`). When that link is declared on an interface
/// the pointer is flattened, so the only join tables that exist are the
/// implementors' (`"Individual.notifications"`) — nothing is ever created at
/// the interface's own name, and expecting a trigger there makes every
/// subsequent diff think one is missing.
fn junction_table_belongs_to_an_interface(schema: &SchemaDescriptor, td: &TypeDescriptor) -> bool {
    let Some((owner_table, _)) = td.table.rsplit_once('.') else {
        return false;
    };
    schema
        .types
        .iter()
        .any(|t| t.abstract_ && t.module == td.module && t.table == owner_table)
}

pub fn expected_triggers(
    schema: &SchemaDescriptor,
    type_map: &HashMap<String, (&str, &str)>,
) -> HashMap<(String, String), HashSet<String>> {
    let mut expected: HashMap<(String, String), HashSet<String>> = HashMap::new();

    for info in crate::export::interface_exclusive_trigger_infos(schema) {
        expected
            .entry((info.impl_module.clone(), info.impl_table.clone()))
            .or_default()
            .extend([info.ins_trigger_name, info.upd_trigger_name]);
    }
    for info in crate::export::deletion_policy_trigger_infos(schema, type_map) {
        expected
            .entry((info.table_module.clone(), info.table_name.clone()))
            .or_default()
            .insert(info.trigger_name);
    }
    for info in crate::export::signal_trigger_infos(schema) {
        expected
            .entry((info.table_module.clone(), info.table_name.clone()))
            .or_default()
            .insert(info.trigger_name);
    }
    for (module, table, name) in crate::export::user_trigger_names(schema) {
        expected.entry((module, table)).or_default().insert(name);
    }

    // Cache-invalidation trigger — every concrete table and every
    // multi-link junction table (or junction-backed single link's own
    // physical table), unconditionally (not gated by `[cache].enabled`;
    // see the cache layer plan's design decision).
    let mut cache_trigger_tables: HashSet<(String, String)> = HashSet::new();
    for td in &schema.types {
        if td.abstract_ || junction_table_belongs_to_an_interface(schema, td) {
            continue;
        }
        cache_trigger_tables.insert((td.module.clone(), td.table.clone()));
        if !td.junction {
            for ml in &td.multilinks {
                cache_trigger_tables.insert((td.module.clone(), format!("{}.{}", td.table, ml.name)));
            }
            for l in &td.links {
                if !l.is_junction_backed() {
                    continue;
                }
                cache_trigger_tables.insert((td.module.clone(), format!("{}.{}", td.table, l.name)));
            }
        }
    }
    for key in cache_trigger_tables {
        expected
            .entry(key)
            .or_default()
            .insert("pylon_cache_invalidate".to_string());
    }

    expected
}

// ── Rename candidates ─────────────────────────────────────────────────────────

/// A detected potential type (table) rename: a dropped table whose column
/// structure closely matches a newly-created type.
#[derive(Debug, Clone)]
pub struct TypeRenameCandidate {
    pub old_module: String,
    pub old_table: String,
    pub new_module: String,
    pub new_table: String,
    /// Python-level type name for the new type (used in the prompt).
    pub new_type_name: String,
    /// Jaccard similarity of column sets: 0.0–1.0.
    pub confidence: f64,
}

/// A detected potential column rename within an existing table: a dropped
/// column and an added column with the same Postgres type.
#[derive(Debug)]
pub struct ColRenameCandidate {
    pub module: String,
    pub table: String,
    pub old_col: String,
    pub new_col: String,
    pub pg_type: String,
}

/// A column that is being made NOT NULL but currently contains (or could
/// contain) NULL rows, requiring a fill expression to backfill existing rows
/// before the constraint can be added.
#[derive(Debug)]
pub struct FillRequired {
    /// Schema / Postgres schema name of the table.
    pub module: String,
    pub table: String,
    pub column: String,
    pub pg_type: String,
    /// Python-level type name — used in the prompt ("property 'x' of 'Post'").
    pub type_name: String,
    /// True when the column doesn't exist yet (ADD COLUMN); false when it
    /// already exists as nullable (nullability change).
    pub is_new_column: bool,
    /// The schema-level `default=` SQL, if one is declared.  When present it
    /// can be used as an automatic fill expression without prompting the user.
    pub default_sql: Option<String>,
}

// ── Diff operation ─────────────────────────────────────────────────────────────

/// A single DDL operation produced by the diff engine.
#[derive(Debug, Clone)]
pub struct DiffOp {
    pub sql: String,
    /// When true the statement must run outside any transaction wrapper —
    /// i.e. it uses `CONCURRENTLY`. `pylon migration create` will insert a
    /// `-- pylon:step non-transactional` marker before these ops.
    pub non_transactional: bool,
}

// ── Migration steps ─────────────────────────────────────────────────────────
//
// One logical schema-level question ("did you create scalar type 'X'?"),
// bundling every DDL statement that answers it — so an interactive caller
// can confirm/reject one object at a time instead of a flat DDL dump.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Create,
    Alter,
    Drop,
    Rename,
}

impl Verb {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verb::Create => "create",
            Verb::Alter => "alter",
            Verb::Drop => "drop",
            Verb::Rename => "rename",
        }
    }
}

/// Stable identity an emitted step is grouped by. Every DDL statement that
/// answers the same logical question (e.g. every column/FK/trigger change
/// to one table) shares one key and therefore one step.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OpKey {
    Module(String),
    /// Covers enums, custom scalar domains, and sequence scalars — all
    /// three share one object identity (a scalar can only be one of them).
    Scalar(String, String),
    /// One tuple's composite type, by `(pg schema, type name)` — created or
    /// dropped on its own.
    TupleType(String, String),
    /// Every composite type being *replaced*, as one step.
    ///
    /// Unlike a create or a drop, replacing one is not an independent piece
    /// of work: each replacement type has to exist before any column moves
    /// to it, and every column has to have moved before any of the types
    /// they held can be dropped. Keyed without a name because the set is the
    /// unit — a type nested in another cannot have its own step ordered
    /// against the step of the type holding it.
    TupleTypeRebuild,
    /// Covers a concrete type's own table plus everything folded into it:
    /// column/FK diffs, junction tables for its multi-/through-links,
    /// vector/search index columns, and constraint/deletion/signal/cache
    /// triggers — a user thinks of all of these as "altering type X", not
    /// as separate objects.
    Table(String, String),
    Function(String, String),
    View(String, String),
    /// A table's foreign keys, deliberately *not* folded into `Table`.
    ///
    /// Steps render in insertion order and same-key ops merge into the step
    /// that already exists, so an FK keyed by its own table would be emitted
    /// inside that table's `CREATE TABLE` step — before any table created
    /// later. That made correctness depend on `topo_sort_types` finding a
    /// perfect order, which it cannot when links form a cycle (a
    /// self-referencing optional link is enough). Giving foreign keys their
    /// own key puts every one of them after every table, so the order of the
    /// table steps stops mattering.
    ForeignKey(String, String),
}

#[derive(Debug)]
pub struct MigrationStep {
    /// `"did you {verb} {object_desc}?"` — matches the phrasing convention
    /// this feature is modeled on.
    pub prompt: String,
    pub verb: Verb,
    /// e.g. `"scalar type 'perspective::DomainStatus'"`.
    pub object_desc: String,
    /// Every statement that answers this one question, in emission order.
    /// A statement may contain a `\(placeholder)` token — see
    /// `required_input` — that the caller must substitute before executing it.
    pub ddl: Vec<DiffOp>,
    pub op_key: OpKey,
    /// Free-form expressions the caller must supply before this step's `ddl`
    /// is usable — e.g. a conversion expression for a property's type
    /// change. Empty for the common case.
    pub required_input: Vec<RequiredInput>,
}

impl MigrationStep {
    /// This step's DDL with every `\(placeholder)` token substituted —
    /// `overrides.get(placeholder)` if present, else that input's own
    /// `default_expr`. Statements naming no placeholder pass through as-is.
    pub fn resolved_ddl(&self, overrides: &HashMap<String, String>) -> Vec<DiffOp> {
        self.ddl
            .iter()
            .map(|op| {
                let mut sql = op.sql.clone();
                for input in &self.required_input {
                    let value = overrides.get(&input.placeholder).unwrap_or(&input.default_expr);
                    sql = sql.replace(&format!("\\({})", input.placeholder), value);
                }
                DiffOp {
                    sql,
                    non_transactional: op.non_transactional,
                }
            })
            .collect()
    }
}

/// One `\(placeholder)` token embedded in a step's DDL that the caller must
/// resolve to a PyQL expression (compiled via `query::compile_fill_expr`,
/// evaluated against `type_name`) before executing that statement — mirrors
/// how a fill expression is resolved, just for a type-change's conversion
/// expression instead of a backfill.
#[derive(Debug, Clone)]
pub struct RequiredInput {
    /// The `\(name)` token to substitute in the owning step's DDL text.
    pub placeholder: String,
    /// Prompt text for the caller to show the user.
    pub prompt: String,
    /// A reasonable default expression — the caller may offer this and
    /// accept it on an empty response, matching how a fill's declared
    /// default is offered.
    pub default_expr: String,
    /// Qualified type name to compile the user's PyQL expression against.
    pub type_name: String,
}

fn verbosename_module(name: &str) -> String {
    format!("module '{name}'")
}

/// Is this a CHECK constraint Pylon named — `{table}[_{column}]_{hash}_check`?
/// The 8-hex-digit segment is what distinguishes one from a hand-written
/// constraint that happens to end in `_check`.
fn is_generated_check_name(name: &str) -> bool {
    // A name Postgres cut at 63 bytes lost some or all of its `_check`.
    let suffix = if name.len() == 63 {
        ["_check", "_chec", "_che", "_ch", "_c", "_"]
            .into_iter()
            .find(|s| name.ends_with(s))
            .unwrap_or("")
    } else {
        "_check"
    };
    let Some(rest) = name.strip_suffix(suffix) else {
        return false;
    };
    match rest.rsplit_once('_') {
        Some((prefix, hash)) => !prefix.is_empty() && hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()),
        None => false,
    }
}

/// `DROP CONSTRAINT` for every Pylon-named CHECK the database has on
/// `(module, table)`, recording each in `dropped` so that Phase 6c puts back
/// the ones the schema still declares and Phase 11.9 does not drop them a
/// second time.
///
/// `ALTER COLUMN … TYPE` re-validates every constraint on the table against
/// the *new* type, so a check whose predicate calls a type-specific function
/// on the column being retyped makes the statement fail outright: a
/// `MaxLen(16)` compiled to `char_length("platform") <= 16` becomes
/// `char_length(access."ClientPlatform")` the moment that property turns into
/// an enum, and no such function exists. The migration could not be applied
/// at all — not to a populated table, not to an empty one — so every column
/// type change takes the table's checks off ahead of itself.
///
/// All of them, not only the ones naming the column being retyped: a
/// `DbCheck` carries nothing but its name, so a type-level `Expression`
/// constraint (named `{table}_{hash}_check`) says nothing about which columns
/// it reads, and a property-level one keeps the old column's name across a
/// rename. Putting back a check that would have survived untouched costs one
/// more scan of a table the type change is already rewriting.
fn drop_generated_checks(
    module: &str,
    table: &str,
    existing: &DbTable,
    ops: &mut Vec<DiffOp>,
    dropped: &mut HashSet<(String, String, String)>,
) {
    for check in &existing.checks {
        if !is_generated_check_name(&check.constraint_name) {
            continue;
        }
        push_tx(
            ops,
            format!(
                "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {};",
                qn(module, table),
                qi(&check.constraint_name)
            ),
        );
        dropped.insert((module.to_string(), table.to_string(), check.constraint_name.clone()));
    }
}

/// Covers both enums and custom scalar domains — Pylon describes both as
/// "scalar type" in migration prompts, matching how neither reads naturally
/// as its own separate noun to someone reviewing a schema change.
fn verbosename_scalar(module: &str, name: &str) -> String {
    format!("scalar type '{module}::{name}'")
}

/// A declared named tuple is named; a structural one has only its shape, so
/// that is what identifies it to a reader (`tuple type 'tuple<name: text>'`)
/// — the same string its generated type name carries as a comment.
fn verbosename_tuple_type(t: &crate::schema::tuple_type::TupleType) -> String {
    match &t.nominal {
        Some(qname) => format!("tuple type '{qname}'"),
        None => format!("tuple type '{}'", t.signature),
    }
}

fn verbosename_type(module: &str, name: &str) -> String {
    format!("object type '{module}::{name}'")
}

fn verbosename_interface(module: &str, name: &str) -> String {
    format!("interface type '{module}::{name}'")
}

fn verbosename_function(module: &str, name: &str) -> String {
    format!("function '{module}::{name}'")
}

/// Accumulates `DiffOp`s into `MigrationStep`s keyed by `OpKey`, preserving
/// first-insertion order — except that a foreign-key step always renders
/// after every step that creates a table (see `finish`). A key's
/// verb/description are fixed by whichever call inserts it first; later
/// calls under the same key just append DDL (and any required-input
/// entries).
#[derive(Default)]
struct StepBuilder {
    order: Vec<OpKey>,
    drafts: HashMap<OpKey, (Verb, String, Vec<DiffOp>, Vec<RequiredInput>)>,
    /// Keys whose DDL creates a table, so `finish` knows which steps every
    /// foreign key has to wait for. Derived from the statements themselves
    /// rather than flagged at the call site: a new table emitter that
    /// forgot to flag itself would reintroduce an unapplyable migration,
    /// and the only way to create one here is to emit a `CREATE TABLE`.
    creates_table: HashSet<OpKey>,
}

impl StepBuilder {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, key: OpKey, verb: Verb, object_desc: impl Into<String>, op: DiffOp) {
        self.extend(key, verb, object_desc, vec![op]);
    }

    fn extend(&mut self, key: OpKey, verb: Verb, object_desc: impl Into<String>, ops: Vec<DiffOp>) {
        self.extend_with_input(key, verb, object_desc, ops, vec![]);
    }

    fn extend_with_input(
        &mut self,
        key: OpKey,
        verb: Verb,
        object_desc: impl Into<String>,
        ops: Vec<DiffOp>,
        inputs: Vec<RequiredInput>,
    ) {
        if ops.is_empty() && inputs.is_empty() {
            return;
        }
        if ops.iter().any(|op| op.sql.trim_start().starts_with("CREATE TABLE")) {
            self.creates_table.insert(key.clone());
        }
        use std::collections::hash_map::Entry;
        match self.drafts.entry(key.clone()) {
            Entry::Occupied(mut e) => {
                e.get_mut().2.extend(ops);
                e.get_mut().3.extend(inputs);
            }
            Entry::Vacant(e) => {
                e.insert((verb, object_desc.into(), ops, inputs));
                self.order.push(key);
            }
        }
    }

    /// Where a key's step currently sits in render order, if it has one yet.
    fn position(&self, key: &OpKey) -> Option<usize> {
        self.order.iter().position(|existing| existing == key)
    }

    /// Insertion order, with every foreign-key step that landed ahead of a
    /// table-creating one moved to just behind the last of those.
    ///
    /// `OpKey::ForeignKey` exists to keep foreign keys out of their own
    /// table's step precisely so they can render after every table, but
    /// insertion order alone does not deliver that: a junction table's
    /// `CREATE TABLE` is folded into its *owner's* `OpKey::Table` step
    /// (Phase 7), and when that owner's table already exists with no other
    /// column change, Phase 4/5 contributes nothing, so the owner's step
    /// does not exist yet when Phase 6b opens the junction's foreign-key
    /// step. The result was a migration that added a constraint to a table
    /// three statements before creating it.
    ///
    /// Only the steps that have to move do, so every other step keeps the
    /// position its phase gave it.
    fn deferred_fk_order(order: Vec<OpKey>, creates_table: &HashSet<OpKey>) -> Vec<OpKey> {
        let Some(last_create) = order.iter().rposition(|key| creates_table.contains(key)) else {
            return order;
        };
        let mut reordered = Vec::with_capacity(order.len());
        let mut deferred = Vec::new();
        for (i, key) in order.into_iter().enumerate() {
            if i < last_create && matches!(key, OpKey::ForeignKey(..)) {
                deferred.push(key);
                continue;
            }
            reordered.push(key);
            // `last_create` names a table-creating step, which a foreign-key
            // step never is, so this index is always one that was kept.
            if i == last_create {
                reordered.append(&mut deferred);
            }
        }
        reordered
    }

    fn finish(self) -> Vec<MigrationStep> {
        let Self {
            order,
            mut drafts,
            creates_table,
        } = self;
        Self::deferred_fk_order(order, &creates_table)
            .into_iter()
            .map(|key| {
                let (verb, object_desc, ddl, required_input) = drafts.remove(&key).unwrap();
                let prompt = format!("did you {} {}?", verb.as_str(), object_desc);
                MigrationStep {
                    prompt,
                    verb,
                    object_desc,
                    ddl,
                    op_key: key,
                    required_input,
                }
            })
            .collect()
    }
}

/// Guidance for re-diffing after a rejected rename candidate — mirrors the
/// two ambiguity detectors below; a plain create/alter/drop has no
/// alternative reading to search for, so rejecting one of those just
/// excludes it (handled by the interactive caller, not here).
#[derive(Debug, Default, Clone)]
pub struct Guidance {
    /// `(old_module, old_table, new_module, new_table)` tuples the caller
    /// has rejected as a rename — never propose these again.
    pub banned_type_renames: HashSet<(String, String, String, String)>,
    /// `(module, table, old_col, new_col)` tuples the caller has rejected
    /// as a rename.
    pub banned_col_renames: HashSet<(String, String, String, String)>,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Compute ordered DDL SQL strings to bring a database in sync with `target`.
/// All statements use plain (non-CONCURRENTLY) index creation — suitable for
/// `watch` mode where everything runs inside a single transaction.
pub fn diff_schema(target: &SchemaDescriptor, current: &DbState) -> Result<Vec<String>, String> {
    Ok(flatten_ops(diff_inner(target, current, false, &HashMap::new())?)
        .into_iter()
        .map(|op| op.sql)
        .collect())
}

/// Compute ordered `DiffOp`s suitable for a migration file body.
/// Index creation on pre-existing tables uses `CONCURRENTLY` and is marked
/// `non_transactional = true` so `create` can insert step-boundary markers.
pub fn diff_schema_ops(target: &SchemaDescriptor, current: &DbState) -> Result<Vec<DiffOp>, String> {
    Ok(flatten_ops(diff_inner(target, current, true, &HashMap::new())?))
}

/// True when `target` differs from `previous` in ANY way at all — not just
/// the DDL-visible parts `diff_schema_steps`/`diff_schema_ops` can see.
///
/// Some schema semantics have zero physical Postgres footprint: a
/// property/link's `is_readonly` flag, mutation `rewrites`, computed
/// pointers, session/computed globals, and (once added) pub/sub `Channel`
/// declarations are all enforced purely by `pylon-core`'s own compiler
/// consulting `SchemaDescriptor` — there is no column, constraint, or
/// catalog object for live-database introspection (`DbState`) to ever see,
/// no matter how they change. Before this function existed, a schema edit
/// confined to one of these was **structurally invisible** to `migration
/// create`/`watch`: `diff_schema_steps`/`diff_schema_ops` would report zero
/// DDL, the CLI would print "No schema changes detected" and exit, and
/// `_pylon."Schema"` (what every connecting client actually compiles
/// against — see `pylon.client._install_migrated_schema`) would never be
/// updated. That's not "changing it doesn't require a migration" (the
/// intended, documented behavior for e.g. `readonly`) — it's "changing it
/// can *never* be migrated at all," permanently, until some unrelated
/// DDL-visible change happens to piggyback one through.
///
/// Deliberately does **not** enumerate which fields are DDL-invisible —
/// that list has already grown twice (`readonly`/rewrites, then `Channel`)
/// and would silently miss the next one. Instead this compares the two
/// schemas' full JSON content (the same `serde_json` round-trip already
/// used for `_pylon."Schema"` storage — see `SchemaDescriptor::to_json`/
/// `from_json` in `pylon-py`), so *any* field on *any* descriptor —
/// present now or added later — is covered automatically. Callers combine
/// this with `diff_schema_steps`/`diff_schema_ops`'s own result: if there
/// are DDL steps, this check is redundant (a migration is already
/// happening); it only changes behavior in the previously-broken case,
/// zero DDL steps but real content drift.
///
/// `previous = None` (no migration has ever been applied to this database
/// yet) compares against an empty `SchemaDescriptor` — matches `target`
/// only when `target` itself is completely empty.
pub fn schema_content_changed(target: &SchemaDescriptor, previous: Option<&SchemaDescriptor>) -> bool {
    let previous = previous.cloned().unwrap_or_default();
    // `.ok()` + compare-as-Option rather than `.expect()`: a serialization
    // failure here would be a `serde` bug, not a real difference in schema
    // content — but crashing `migration create` over it would be worse
    // than just treating that (should-never-happen) case as "unchanged".
    serde_json::to_value(target).ok() != serde_json::to_value(&previous).ok()
}

/// Compute the diff as one `MigrationStep` per logical schema-level question
/// — for an interactive caller that confirms/rejects one object at a time
/// instead of a flat DDL dump. `fill_index` marks columns whose NOT NULL
/// constraint is deferred to a caller-supplied backfill (see
/// `diff_schema_ops_with_renames_and_fills`'s doc comment).
pub fn diff_schema_steps(
    target: &SchemaDescriptor,
    current: &DbState,
    fill_index: &HashMap<(String, String), HashSet<String>>,
) -> Result<Vec<MigrationStep>, String> {
    diff_inner(target, current, true, fill_index)
}

/// Flattens steps to a plain `DiffOp` list for every non-interactive caller
/// (`watch`, `diff_schema_ops`, squash) — resolving any `\(placeholder)`
/// token to its `RequiredInput::default_expr` along the way, since these
/// callers have no interactive loop to ask the user for an override. The
/// interactive path (`diff_schema_steps`) returns `MigrationStep`s
/// untouched instead, placeholders and all, for the caller to resolve itself.
fn flatten_ops(steps: Vec<MigrationStep>) -> Vec<DiffOp> {
    let no_overrides = HashMap::new();
    steps.iter().flat_map(|s| s.resolved_ddl(&no_overrides)).collect()
}

/// Detect potential type (table) renames: tables that exist in `current` but
/// not in `target`, paired with types that exist in `target` but not in
/// `current`, where the column-set Jaccard similarity meets a threshold.
/// Candidates already rejected once (`guidance.banned_type_renames`) are
/// never proposed again — a re-diff after "no" should offer something else.
pub fn detect_type_renames(
    target: &SchemaDescriptor,
    current: &DbState,
    guidance: &Guidance,
) -> Vec<TypeRenameCandidate> {
    let target_keys: HashSet<(&str, &str)> = target
        .types
        .iter()
        .filter(|t| !t.abstract_ && !t.junction)
        .map(|t| (t.module.as_str(), t.table.as_str()))
        .collect();
    let current_keys: HashSet<(&str, &str)> = current
        .tables
        .iter()
        .map(|t| (t.schema.as_str(), t.name.as_str()))
        .collect();

    // A junction table (`Owner.link`) is never a candidate of its own: it goes
    // wherever its owner goes.
    let dropped: Vec<&DbTable> = current
        .tables
        .iter()
        .filter(|t| !t.name.contains('.'))
        .filter(|t| !target_keys.contains(&(t.schema.as_str(), t.name.as_str())))
        .collect();
    let created: Vec<&TypeDescriptor> = target
        .types
        .iter()
        .filter(|t| !t.abstract_ && !t.junction)
        .filter(|t| !current_keys.contains(&(t.module.as_str(), t.table.as_str())))
        .collect();

    if dropped.is_empty() || created.is_empty() {
        return vec![];
    }

    // Compared column for column, link columns included: a type that is
    // mostly links would otherwise look nothing like its own table.
    let expected = schema_to_db_state(target);
    let expected_cols: HashMap<(&str, &str), HashSet<&str>> = expected
        .tables
        .iter()
        .map(|t| {
            (
                (t.schema.as_str(), t.name.as_str()),
                t.columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .filter(|n| !n.starts_with("__"))
                    .collect(),
            )
        })
        .collect();

    let mut candidates: Vec<TypeRenameCandidate> = Vec::new();
    for dropped_t in &dropped {
        let old_cols: HashSet<&str> = dropped_t
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .filter(|n| !n.starts_with("__"))
            .collect();
        for new_type in &created {
            let new_cols = expected_cols
                .get(&(new_type.module.as_str(), new_type.table.as_str()))
                .cloned()
                .unwrap_or_else(|| new_type.properties.iter().map(|p| p.name.as_str()).collect());
            let intersection = old_cols.intersection(&new_cols).count();
            let union_size = old_cols.union(&new_cols).count();
            if union_size == 0 {
                continue;
            }
            let confidence = intersection as f64 / union_size as f64;
            let banned = guidance.banned_type_renames.contains(&(
                dropped_t.schema.clone(),
                dropped_t.name.clone(),
                new_type.module.clone(),
                new_type.table.clone(),
            ));
            if confidence >= 0.4 && !banned {
                candidates.push(TypeRenameCandidate {
                    old_module: dropped_t.schema.clone(),
                    old_table: dropped_t.name.clone(),
                    new_module: new_type.module.clone(),
                    new_table: new_type.table.clone(),
                    new_type_name: new_type.name.clone(),
                    confidence,
                });
            }
        }
    }
    candidates.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    candidates
}

/// The type renames clear enough to take without asking — the alternative is
/// dropping the table with its rows. A candidate qualifies when it is the
/// best match for both its old table and its new type, with no tie for
/// either, and its columns match closely: half of them for a type that only
/// moved to another module under its own name, most of them for one whose
/// name changed. A tie is broken in favour of the candidate keeping its name
/// and is otherwise nobody's.
///
/// Only for a table `previous`, the schema the database was last migrated
/// to, declared as that type. A same-named table Pylon never created — a
/// database being adopted, another project's module — is not a type that
/// moved, and quietly taking it over would be its own surprise.
pub fn detect_unambiguous_renames(
    target: &SchemaDescriptor,
    current: &DbState,
    previous: Option<&SchemaDescriptor>,
) -> Vec<TypeRenameCandidate> {
    let Some(previous) = previous else {
        return vec![];
    };
    let declared = |module: &str, table: &str| {
        previous
            .types
            .iter()
            .any(|t| !t.abstract_ && !t.junction && t.module == module && t.table == table)
    };
    let candidates: Vec<TypeRenameCandidate> = detect_type_renames(target, current, &Guidance::default())
        .into_iter()
        .filter(|c| declared(&c.old_module, &c.old_table))
        .collect();
    let keeps_name = |c: &TypeRenameCandidate| c.old_table == c.new_table;
    let rank = |c: &TypeRenameCandidate| (c.confidence, keeps_name(c));
    let beats = |a: (f64, bool), b: (f64, bool)| a.0 > b.0 || (a.0 == b.0 && a.1 && !b.1);
    let unrivalled = |c: &TypeRenameCandidate| {
        candidates
            .iter()
            .filter(|o| !std::ptr::eq(*o, c))
            .filter(|o| {
                (o.old_module == c.old_module && o.old_table == c.old_table)
                    || (o.new_module == c.new_module && o.new_table == c.new_table)
            })
            .all(|o| beats(rank(c), rank(o)))
    };
    candidates
        .iter()
        .filter(|c| c.confidence >= if keeps_name(c) { 0.5 } else { 0.8 })
        .filter(|c| unrivalled(c))
        .cloned()
        .collect()
}

/// The DDL that carries out confirmed renames. A renamed or moved type takes
/// its junction tables (`Owner.link`) along, or their rows would be dropped
/// with the old names.
pub fn type_rename_ddl(
    current: &DbState,
    type_renames: &[(String, String, String, String)],
    col_renames: &[(String, String, String, String)],
) -> Vec<DiffOp> {
    let mut ops: Vec<DiffOp> = Vec::new();
    let mut created_schemas: HashSet<&str> = HashSet::new();
    for (old_mod, old_table, new_mod, new_table) in type_renames {
        // Runs ahead of the rest of the diff, so ahead of its `CREATE SCHEMA`.
        if old_mod != new_mod
            && new_mod != "default"
            && !current.schemas.contains(new_mod)
            && created_schemas.insert(new_mod)
        {
            push_tx(&mut ops, format!("CREATE SCHEMA IF NOT EXISTS {};", pg_schema(new_mod)));
        }
        let junction_prefix = format!("{old_table}.");
        let junctions = current
            .tables
            .iter()
            .filter(|t| &t.schema == old_mod)
            .filter_map(|t| t.name.strip_prefix(&junction_prefix))
            .map(|suffix| (format!("{old_table}.{suffix}"), format!("{new_table}.{suffix}")));
        for (old_name, new_name) in std::iter::once((old_table.clone(), new_table.clone())).chain(junctions) {
            if old_mod != new_mod {
                push_tx(
                    &mut ops,
                    format!(
                        "ALTER TABLE {} SET SCHEMA {};",
                        qn(old_mod, &old_name),
                        pg_schema(new_mod)
                    ),
                );
            }
            if old_name != new_name {
                push_tx(
                    &mut ops,
                    format!("ALTER TABLE {} RENAME TO {};", qn(new_mod, &old_name), qi(&new_name)),
                );
            }
            if old_table != new_table {
                push_tx(
                    &mut ops,
                    rename_prefixed_names_sql(new_mod, &new_name, old_table, new_table),
                );
            }
        }
    }
    for (module, table, old_col, new_col) in col_renames {
        push_tx(
            &mut ops,
            format!(
                "ALTER TABLE {} RENAME COLUMN {} TO {};",
                qn(module, table),
                qi(old_col),
                qi(new_col)
            ),
        );
    }
    ops
}

/// Detect potential column renames within tables that exist in both `current`
/// and `target`. A candidate is a (dropped_col, added_col) pair in the same
/// table with the same Postgres type. Candidates already rejected once
/// (`guidance.banned_col_renames`) are never proposed again.
pub fn detect_col_renames(
    target: &SchemaDescriptor,
    current: &DbState,
    guidance: &Guidance,
) -> Vec<ColRenameCandidate> {
    let cur_tables: HashMap<(&str, &str), &DbTable> = current
        .tables
        .iter()
        .map(|t| ((t.schema.as_str(), t.name.as_str()), t))
        .collect();

    let mut candidates: Vec<ColRenameCandidate> = Vec::new();
    for td in &target.types {
        if td.abstract_ || td.junction {
            continue;
        }
        let Some(cur) = cur_tables.get(&(td.module.as_str(), td.table.as_str())) else {
            continue;
        };

        // Target columns as owned Vec to avoid temporary String lifetime issues.
        let target_cols: Vec<(String, String)> = td
            .properties
            .iter()
            .map(|p| (p.name.clone(), col_type_str(p, &td.module)))
            .chain(
                td.links
                    .iter()
                    .filter(|l| !l.is_junction_backed())
                    .map(|l| (format!("{}_id", l.name), "uuid".to_string())),
            )
            .collect();

        // Current columns (skip internal __*__ columns).
        let cur_cols: Vec<(&str, &str)> = cur
            .columns
            .iter()
            .filter(|c| !c.name.starts_with("__"))
            .map(|c| (c.name.as_str(), c.pg_type.as_str()))
            .collect();

        // Dropped: in current but not in target.
        let dropped: Vec<(&str, &str)> = cur_cols
            .iter()
            .copied()
            .filter(|(name, _)| !target_cols.iter().any(|(t, _)| t.as_str() == *name))
            .collect();
        // Added: in target but not in current.
        let added: Vec<(&str, &str)> = target_cols
            .iter()
            .filter(|(name, _)| !cur_cols.iter().any(|&(c, _)| c == name.as_str()))
            .map(|(n, t)| (n.as_str(), t.as_str()))
            .collect();

        if dropped.is_empty() || added.is_empty() {
            continue;
        }

        // Match dropped↔added pairs by Postgres type.
        // Only propose when unambiguous: exactly one dropped and one added per type.
        let mut dropped_by_type: HashMap<&str, Vec<&str>> = HashMap::new();
        for (name, pg_type) in &dropped {
            dropped_by_type.entry(pg_type).or_default().push(name);
        }
        let mut added_by_type: HashMap<&str, Vec<&str>> = HashMap::new();
        for (name, pg_type) in &added {
            added_by_type.entry(pg_type).or_default().push(name);
        }

        for (pg_type, dropped_names) in &dropped_by_type {
            if let Some(added_names) = added_by_type.get(pg_type)
                && dropped_names.len() == 1
                && added_names.len() == 1
            {
                let banned = guidance.banned_col_renames.contains(&(
                    td.module.clone(),
                    td.table.clone(),
                    dropped_names[0].to_string(),
                    added_names[0].to_string(),
                ));
                if !banned {
                    candidates.push(ColRenameCandidate {
                        module: td.module.clone(),
                        table: td.table.clone(),
                        old_col: dropped_names[0].to_string(),
                        new_col: added_names[0].to_string(),
                        pg_type: pg_type.to_string(),
                    });
                }
            }
        }
    }
    candidates
}

/// Detect all properties that are being made NOT NULL but whose existing rows
/// may contain NULL values and therefore require a fill expression.
///
/// Returns a `FillRequired` for:
/// - New NOT NULL columns without a schema-level `default=` on existing tables.
/// - Existing nullable columns that the target marks as NOT NULL (with or without
///   a default — the default is surfaced as `default_sql` for auto-fill).
///
/// New tables are excluded (no rows yet).  PK columns are excluded (always NOT
/// NULL by definition).
pub fn detect_fill_required(target: &SchemaDescriptor, current: &DbState) -> Vec<FillRequired> {
    let cur_tables: HashMap<(&str, &str), &DbTable> = current
        .tables
        .iter()
        .map(|t| ((t.schema.as_str(), t.name.as_str()), t))
        .collect();

    let mut result: Vec<FillRequired> = Vec::new();

    for td in &target.types {
        if td.abstract_ || td.junction {
            continue;
        }
        let Some(cur) = cur_tables.get(&(td.module.as_str(), td.table.as_str())) else {
            continue;
        };

        let cur_col_map: HashMap<&str, &DbColumn> = cur.columns.iter().map(|c| (c.name.as_str(), c)).collect();

        for p in &td.properties {
            if p.nullable || p.is_pk {
                continue;
            }
            match cur_col_map.get(p.name.as_str()) {
                None => {
                    // New required column — only needs a fill when there's no default.
                    if p.default_sql.is_none() {
                        result.push(FillRequired {
                            module: td.module.clone(),
                            table: td.table.clone(),
                            column: p.name.clone(),
                            pg_type: col_type_str(p, &td.module),
                            type_name: td.name.clone(),
                            is_new_column: true,
                            default_sql: None,
                        });
                    }
                }
                Some(cur_col) if cur_col.nullable => {
                    // Existing nullable column becoming NOT NULL.
                    result.push(FillRequired {
                        module: td.module.clone(),
                        table: td.table.clone(),
                        column: p.name.clone(),
                        pg_type: col_type_str(p, &td.module),
                        type_name: td.name.clone(),
                        is_new_column: false,
                        default_sql: p.default_sql.clone(),
                    });
                }
                _ => {}
            }
        }

        for l in &td.links {
            if l.nullable || l.is_junction_backed() {
                continue;
            }
            let col = format!("{}_id", l.name);
            match cur_col_map.get(col.as_str()) {
                None => {
                    result.push(FillRequired {
                        module: td.module.clone(),
                        table: td.table.clone(),
                        column: col,
                        pg_type: "uuid".to_string(),
                        type_name: td.name.clone(),
                        is_new_column: true,
                        default_sql: None,
                    });
                }
                Some(cur_col) if cur_col.nullable => {
                    result.push(FillRequired {
                        module: td.module.clone(),
                        table: td.table.clone(),
                        column: col,
                        pg_type: "uuid".to_string(),
                        type_name: td.name.clone(),
                        is_new_column: false,
                        default_sql: None,
                    });
                }
                _ => {}
            }
        }
    }
    result
}

/// Rewrite `state` as though the confirmed renames had already happened, so
/// the diff that follows sees the new names as present and reports only the
/// differences that aren't the rename.
///
/// The rename DDL itself is *not* emitted here, because its two callers
/// disagree about who owns it: the flat-`DiffOp` form emits it alongside
/// this, while the `MigrationStep` form leaves it to whoever resolved the
/// renames in the first place. What they can't disagree about is this edit
/// — it has to describe exactly what the rename DDL does, or the diff
/// re-derives as a DROP + CREATE the very rename it was told about.
fn apply_renames(
    state: &mut DbState,
    type_renames: &[(String, String, String, String)],
    col_renames: &[(String, String, String, String)],
) {
    for (old_mod, old_table, new_mod, new_table) in type_renames {
        if !state.schemas.contains(new_mod) {
            state.schemas.push(new_mod.clone());
        }
        // The table itself, then its junction tables — see `type_rename_ddl`.
        let renamed = |schema: &str, name: &str| -> Option<String> {
            if schema != old_mod {
                return None;
            }
            if name == old_table {
                return Some(new_table.clone());
            }
            let suffix = name.strip_prefix(old_table.as_str())?.strip_prefix('.')?;
            Some(format!("{new_table}.{suffix}"))
        };
        for t in &mut state.tables {
            for fk in &mut t.foreign_keys {
                if let Some(name) = renamed(&fk.ref_schema, &fk.ref_table) {
                    fk.ref_schema = new_mod.clone();
                    fk.ref_table = name;
                }
            }
            if let Some(name) = renamed(&t.schema, &t.name) {
                t.schema = new_mod.clone();
                t.name = name;
                // See `rename_prefixed_names_sql`.
                if old_table != new_table {
                    let rename = |n: &mut String| {
                        if let Some(renamed) = renamed_prefix(n, old_table, new_table) {
                            *n = renamed;
                        }
                    };
                    t.indexes.iter_mut().for_each(|i| rename(&mut i.name));
                    t.foreign_keys.iter_mut().for_each(|fk| rename(&mut fk.constraint_name));
                    t.checks.iter_mut().for_each(|c| rename(&mut c.constraint_name));
                }
            }
        }
        // The triggers travel with their table; their functions do not, which
        // is what lets the diff see them as stale.
        for f in &mut state.trigger_functions {
            if let Some(name) = renamed(&f.schema, &f.table) {
                f.schema = new_mod.clone();
                f.table = name;
            }
        }
    }
    for (module, table, old_col, new_col) in col_renames {
        if let Some(t) = state
            .tables
            .iter_mut()
            .find(|t| &t.schema == module && &t.name == table)
            && let Some(col) = t.columns.iter_mut().find(|c| &c.name == old_col)
        {
            col.name = new_col.clone();
        }
    }
}

/// `name` with a renamed table's old name at its front swapped for the new
/// one: every constraint and index Pylon names after a table starts with the
/// table's name and then `_` or `.` (`Product_pkey`, `Product__sku_idx`,
/// `Product.tags_pkey`, `Product_tags_target_fkey`).
fn renamed_prefix(name: &str, old: &str, new: &str) -> Option<String> {
    let rest = name.strip_prefix(old)?;
    (rest.starts_with('_') || rest.starts_with('.')).then(|| format!("{new}{rest}"))
}

/// Renames every constraint and index on `table` named after the table's old
/// name, as `renamed_prefix` does. Left alone, they keep the old name for
/// good, and every diff after compares them against names that never match.
/// Read from the catalog rather than listed: a primary key is not in the
/// recorded state at all, and a name Postgres cut at 63 bytes is only there.
fn rename_prefixed_names_sql(module: &str, table: &str, old: &str, new: &str) -> String {
    let rel = qn(module, table).replace('\'', "''");
    let schema = pg_schema(module);
    let old_lit = old.replace('\'', "''");
    let new_lit = new.replace('\'', "''");
    let matches = |col: &str| {
        format!(
            "left({col}, {len}) = '{old_lit}' AND substr({col}, {next}, 1) IN ('_', '.')",
            len = old.chars().count(),
            next = old.chars().count() + 1
        )
    };
    format!(
        "DO $$ DECLARE r record; BEGIN \
         FOR r IN SELECT conname AS name FROM pg_constraint \
         WHERE conrelid = '{rel}'::regclass AND {con} LOOP \
         EXECUTE format('ALTER TABLE {rel_q} RENAME CONSTRAINT %I TO %I', r.name, \
         '{new_lit}' || substr(r.name, {next})); END LOOP; \
         FOR r IN SELECT i.relname AS name FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
         WHERE x.indrelid = '{rel}'::regclass AND {idx} \
         AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = x.indexrelid) LOOP \
         EXECUTE format('ALTER INDEX {schema_q}.%I RENAME TO %I', r.name, \
         '{new_lit}' || substr(r.name, {next})); END LOOP; END $$;",
        con = matches("conname"),
        idx = matches("i.relname"),
        rel_q = qn(module, table).replace('\'', "''"),
        schema_q = schema.replace('\'', "''"),
        next = old.chars().count() + 1,
    )
}

/// `RENAME CONSTRAINT` for every check a renamed table carries over whose
/// expression is unchanged, so it is not dropped and added again under the
/// new table's name — see `export::check_names_under`. `state` is the one
/// `apply_renames` left, and is updated to match. Grouped by the renamed
/// type's `(module, table)`.
fn renamed_check_ops(
    target: &SchemaDescriptor,
    state: &mut DbState,
    type_renames: &[(String, String, String, String)],
) -> Vec<((String, String), Vec<DiffOp>)> {
    let mut out = Vec::new();
    for (_, old_table, new_mod, new_table) in type_renames {
        if old_table == new_table {
            continue;
        }
        let Some(td) = target
            .types
            .iter()
            .find(|t| &t.module == new_mod && &t.table == new_table)
        else {
            continue;
        };
        let Some(table) = state
            .tables
            .iter_mut()
            .find(|t| &t.schema == new_mod && &t.name == new_table)
        else {
            continue;
        };
        let mut ops = Vec::new();
        for (old_name, new_name) in crate::export::check_names_under(td, old_table) {
            // As `apply_renames` left it: prefix already swapped.
            let Some(carried) = renamed_prefix(&old_name, old_table, new_table) else {
                continue;
            };
            if table
                .checks
                .iter()
                .any(|c| same_identifier(&c.constraint_name, &new_name))
            {
                continue;
            }
            let Some(check) = table
                .checks
                .iter_mut()
                .find(|c| same_identifier(&c.constraint_name, &carried))
            else {
                continue;
            };
            push_tx(
                &mut ops,
                format!(
                    "ALTER TABLE {} RENAME CONSTRAINT {} TO {};",
                    qn(new_mod, new_table),
                    qi(pg_identifier(&check.constraint_name)),
                    qi(&new_name)
                ),
            );
            check.constraint_name = new_name;
        }
        if !ops.is_empty() {
            out.push(((new_mod.clone(), new_table.clone()), ops));
        }
    }
    out
}

/// `current` as it is once the confirmed renames have run. Rename detection
/// looks at this, not `current`, after each confirmed rename: in `current` the
/// old table is still missing from the schema and the new type still missing
/// from the database, so both kept being offered for every other pairing.
pub fn db_state_with_renames(
    current: &DbState,
    type_renames: &[(String, String, String, String)],
    col_renames: &[(String, String, String, String)],
) -> DbState {
    let mut state = current.clone();
    apply_renames(&mut state, type_renames, col_renames);
    state
}

/// Every `(type, property)` one of `t`'s trigger handlers stores a qualified
/// type name in — `insert logging::Audit { type := __new__.__type__ }`. The
/// name is compiled into the trigger as a literal, so a row written before
/// the type was renamed or moved keeps the old one.
fn type_name_columns(t: &TypeDescriptor) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for trig in &t.triggers {
        let h = trig.handler.as_str();
        let lower = h.to_ascii_lowercase();
        let mut from = 0;
        while let Some(found) = h[from..].find("__type__") {
            let at = from + found;
            from = at + "__type__".len();
            let before = h[..at].trim_end();
            let Some(before) = before
                .strip_suffix("__new__.")
                .or_else(|| before.strip_suffix("__old__."))
                .or_else(|| before.strip_suffix('.'))
            else {
                continue;
            };
            let Some(before) = before.trim_end().strip_suffix(":=") else {
                continue;
            };
            let before = before.trim_end();
            let prop_start = before
                .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
                .map_or(0, |i| i + 1);
            let prop = &before[prop_start..];
            // The statement writing it: the nearest `insert X` / `update X`.
            let stmt = ["insert ", "update "]
                .iter()
                .filter_map(|kw| lower[..prop_start].rfind(kw).map(|i| i + kw.len()))
                .max();
            let Some(stmt) = stmt else { continue };
            let rest = h[stmt..].trim_start();
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .unwrap_or(rest.len());
            let qname = &rest[..end];
            if !prop.is_empty() && qname.contains("::") {
                out.push((qname.to_string(), prop.to_string()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `UPDATE`s carrying the qualified names Pylon has stored for renamed or
/// moved types over to the new names: the index and signal outboxes, and
/// every column any trigger handler writes `__type__` into. Any, not just the
/// moved type's own: the rows were written by whatever the type declared at
/// the time, which need not be what it declares now.
fn renamed_type_name_ops(target: &SchemaDescriptor, type_renames: &[(String, String, String, String)]) -> Vec<DiffOp> {
    let mut ops: Vec<DiffOp> = Vec::new();
    for (old_mod, old_table, new_mod, new_table) in type_renames {
        let Some(td) = target
            .types
            .iter()
            .find(|t| &t.module == new_mod && &t.table == new_table)
        else {
            continue;
        };
        let old_name = if td.table == td.name {
            old_table.as_str()
        } else {
            td.name.as_str()
        };
        let old_q = format!("{old_mod}::{old_name}").replace('\'', "''");
        let new_q = format!("{}::{}", td.module, td.name).replace('\'', "''");
        if old_q == new_q {
            continue;
        }
        let columns: Vec<(&TypeDescriptor, String)> = target
            .types
            .iter()
            .flat_map(type_name_columns)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|(qname, prop)| {
                let holder = target
                    .types
                    .iter()
                    .find(|t| format!("{}::{}", t.module, t.name) == qname)?;
                holder
                    .properties
                    .iter()
                    .any(|p| p.name == prop)
                    .then_some((holder, prop))
            })
            .collect();
        for outbox in ["IndexOutbox", "SignalOutbox"] {
            push_tx(
                &mut ops,
                format!("UPDATE _pylon.\"{outbox}\" SET type_name = '{new_q}' WHERE type_name = '{old_q}';"),
            );
        }
        for (holder, column) in &columns {
            push_tx(
                &mut ops,
                format!(
                    "UPDATE {} SET {} = '{new_q}' WHERE {} = '{old_q}';",
                    qn(&holder.module, &holder.table),
                    qi(column),
                    qi(column)
                ),
            );
        }
    }
    ops
}

/// An enum or custom scalar gone from one place and declared in another —
/// under the same name in another module, or, for an enum, under a new name
/// with exactly the same labels. Moved and renamed in place rather than asked
/// about: dropping the old type would take every column of that type down
/// with it.
#[derive(Debug, Clone)]
struct ScalarMove {
    is_enum: bool,
    old_module: String,
    new_module: String,
    old_name: String,
    new_name: String,
    /// A sequence scalar's `{name}_seq`, which moves along.
    sequence: bool,
}

/// Pairs `gone` and `added` `(module, name)`s by name, keeping only the names
/// that occur exactly once on each side.
fn moved_by_name<'a>(
    gone: impl Iterator<Item = (&'a str, &'a str)>,
    added: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String, String)> {
    let mut by_name: HashMap<&str, (Vec<&str>, Vec<&str>)> = HashMap::new();
    for (module, name) in gone {
        by_name.entry(name).or_default().0.push(module);
    }
    for (module, name) in added {
        by_name.entry(name).or_default().1.push(module);
    }
    let mut moves: Vec<(String, String, String)> = by_name
        .into_iter()
        .filter_map(|(name, (gone, added))| match (gone.as_slice(), added.as_slice()) {
            ([old], [new]) => Some((old.to_string(), new.to_string(), name.to_string())),
            _ => None,
        })
        .collect();
    moves.sort();
    moves
}

fn detect_scalar_moves(target: &SchemaDescriptor, current: &DbState) -> Vec<ScalarMove> {
    let target_enums: HashSet<(&str, &str)> = target
        .enums
        .iter()
        .map(|e| (e.module.as_str(), e.name.as_str()))
        .collect();
    let current_enums: HashSet<(&str, &str)> = current
        .enums
        .iter()
        .map(|e| (e.schema.as_str(), e.name.as_str()))
        .collect();
    let enum_moves = moved_by_name(
        current_enums.iter().copied().filter(|k| !target_enums.contains(k)),
        target_enums.iter().copied().filter(|k| !current_enums.contains(k)),
    );

    let target_domains: HashSet<(&str, &str)> = target
        .scalars
        .iter()
        .map(|s| (s.module.as_str(), s.name.as_str()))
        .collect();
    let current_domains: HashSet<(&str, &str)> = current
        .domains
        .iter()
        .map(|d| (d.schema.as_str(), d.name.as_str()))
        .collect();
    let domain_moves = moved_by_name(
        current_domains.iter().copied().filter(|k| !target_domains.contains(k)),
        target_domains.iter().copied().filter(|k| !current_domains.contains(k)),
    );

    // What is left over on both sides, paired by labels: an enum renamed,
    // with or without moving, keeps them. Only a label set that occurs once
    // among the gone and once among the added enums says which is which.
    let moved_enum = |module: &str, name: &str, gone: bool| {
        enum_moves
            .iter()
            .any(|(old, new, n)| n == name && (if gone { old } else { new }) == module)
    };
    let labels = |members: &[String]| {
        let mut sorted: Vec<String> = members.to_vec();
        sorted.sort();
        sorted
    };
    let gone_enums: Vec<(&str, &str, Vec<String>)> = current
        .enums
        .iter()
        .filter(|e| !target_enums.contains(&(e.schema.as_str(), e.name.as_str())))
        .filter(|e| !moved_enum(&e.schema, &e.name, true))
        .map(|e| (e.schema.as_str(), e.name.as_str(), labels(&e.members)))
        .collect();
    let added_enums: Vec<(&str, &str, Vec<String>)> = target
        .enums
        .iter()
        .filter(|e| !current_enums.contains(&(e.module.as_str(), e.name.as_str())))
        .filter(|e| !moved_enum(&e.module, &e.name, false))
        .map(|e| (e.module.as_str(), e.name.as_str(), labels(&e.members)))
        .collect();
    let mut enum_renames: Vec<ScalarMove> = Vec::new();
    for (old_module, old_name, members) in &gone_enums {
        let same = |list: &[(&str, &str, Vec<String>)]| list.iter().filter(|(_, _, m)| m == members).count();
        if members.is_empty() || same(&gone_enums) != 1 || same(&added_enums) != 1 {
            continue;
        }
        let (new_module, new_name, _) = added_enums.iter().find(|(_, _, m)| m == members).unwrap();
        enum_renames.push(ScalarMove {
            is_enum: true,
            old_module: old_module.to_string(),
            new_module: new_module.to_string(),
            old_name: old_name.to_string(),
            new_name: new_name.to_string(),
            sequence: false,
        });
    }
    enum_renames.sort_by(|a, b| (&a.old_module, &a.old_name).cmp(&(&b.old_module, &b.old_name)));

    let enums = enum_moves.into_iter().map(|(old_module, new_module, name)| ScalarMove {
        is_enum: true,
        old_module,
        new_module,
        old_name: name.clone(),
        new_name: name,
        sequence: false,
    });
    let domains = domain_moves.into_iter().map(|(old_module, new_module, name)| {
        let sequence = current
            .sequences
            .iter()
            .any(|s| s.schema == old_module && s.name == format!("{name}_seq"));
        ScalarMove {
            is_enum: false,
            old_module,
            new_module,
            old_name: name.clone(),
            new_name: name,
            sequence,
        }
    });
    enums.chain(enum_renames).chain(domains).collect()
}

/// `current` as it is once `moves` have run. A column of a renamed enum is
/// typed by the new name afterwards too, or the diff would read the rename
/// as a change of the column's type.
fn relocate_scalars(current: &DbState, moves: &[ScalarMove]) -> DbState {
    let mut state = current.clone();
    for m in moves {
        if m.is_enum {
            for e in &mut state.enums {
                if e.schema == m.old_module && e.name == m.old_name {
                    e.schema = m.new_module.clone();
                    e.name = m.new_name.clone();
                }
            }
            if m.old_name != m.new_name {
                for col in state.tables.iter_mut().flat_map(|t| t.columns.iter_mut()) {
                    if let Some(retyped) =
                        retyped_column(&col.pg_type, &m.old_module, &m.old_name, &m.new_module, &m.new_name)
                    {
                        col.pg_type = retyped;
                    }
                }
            }
        } else {
            for d in &mut state.domains {
                if d.schema == m.old_module && d.name == m.old_name {
                    d.schema = m.new_module.clone();
                }
            }
            let seq = format!("{}_seq", m.old_name);
            for s in &mut state.sequences {
                if s.schema == m.old_module && s.name == seq {
                    s.schema = m.new_module.clone();
                }
            }
        }
    }
    state
}

/// `pg_type` (`perspective."Role"`, `"perspective"."Role"[]`, or unqualified
/// for one on the search path) respelled for the type's new module and name,
/// when it names `old_module.old_name` at all.
fn retyped_column(pg_type: &str, old_module: &str, old_name: &str, new_module: &str, new_name: &str) -> Option<String> {
    let (base, suffix) = match pg_type.find("[]") {
        Some(i) => pg_type.split_at(i),
        None => (pg_type, ""),
    };
    let (schema, name) = match base.rsplit_once('.') {
        Some((schema, name)) => (Some(schema.trim_matches('"')), name.trim_matches('"')),
        None => (None, base.trim_matches('"')),
    };
    let old_schema = if old_module == "default" { "public" } else { old_module };
    let same_schema = schema.map_or(old_module == "default", |s| s == old_schema);
    (name == old_name && same_schema).then(|| format!("{}{suffix}", qn(new_module, new_name)))
}

/// Full diff with confirmed renames and fill expressions applied.
///
/// `type_renames`: `(old_module, old_table, new_module, new_table)`.
/// `col_renames`:  `(module, table, old_col, new_col)`.
/// `fills`:        `(module, table, column, sql_expr)` — one entry per column
///                 that needs a backfill before its NOT NULL constraint is set.
///
/// For each fill the function emits:
///   1. `UPDATE … SET col = expr WHERE col IS NULL;`
///   2. `ALTER TABLE … ALTER COLUMN col SET NOT NULL;`
///
/// For newly-added NOT NULL columns that are in the fills list the ADD COLUMN
/// is emitted as nullable so the fill can succeed before the constraint is set.
pub fn diff_schema_ops_with_renames_and_fills(
    target: &SchemaDescriptor,
    current: &DbState,
    type_renames: &[(String, String, String, String)],
    col_renames: &[(String, String, String, String)],
    fills: &[(String, String, String, String)],
) -> Result<Vec<DiffOp>, String> {
    let mut ops: Vec<DiffOp> = Vec::new();
    let mut modified = current.clone();

    // ── Emit the rename DDL ───────────────────────────────────────────────────
    ops.extend(type_rename_ddl(current, type_renames, col_renames));

    // ── ...and make the baseline match what that DDL will have done ───────────
    apply_renames(&mut modified, type_renames, col_renames);
    ops.extend(
        renamed_check_ops(target, &mut modified, type_renames)
            .into_iter()
            .flat_map(|(_, ops)| ops),
    );

    // ── Build fill index so emit_column_diff can defer NOT NULL for fills ─────
    let mut fill_index: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for (module, table, col, _) in fills {
        fill_index
            .entry((module.clone(), table.clone()))
            .or_default()
            .insert(col.clone());
    }

    // ── Standard diff (renames already resolved in `modified`) ───────────────
    let mut diff_ops = flatten_ops(diff_inner(target, &modified, true, &fill_index)?);
    ops.append(&mut diff_ops);

    // ── Fill DDL: UPDATE backfill + SET NOT NULL ──────────────────────────────
    for (module, table, col, fill_expr) in fills {
        push_tx(
            &mut ops,
            format!(
                "UPDATE {} SET {} = {} WHERE {} IS NULL;",
                qn(module, table),
                qi(col),
                fill_expr,
                qi(col)
            ),
        );
        push_tx(
            &mut ops,
            format!(
                "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                qn(module, table),
                qi(col)
            ),
        );
    }

    ops.extend(renamed_type_name_ops(target, type_renames));
    Ok(ops)
}

/// Like `diff_schema_ops_with_renames_and_fills` but returns `MigrationStep`s
/// grouped by object instead of a flat `DiffOp` list — for the interactive
/// confirmation loop. Renames themselves aren't represented as steps here;
/// the caller resolves those first (see `detect_type_renames`/
/// `detect_col_renames` + `Guidance`) and passes the confirmed set in, same
/// as the flat-`DiffOp` version. A fill's `UPDATE` + `SET NOT NULL` folds
/// into its own table's step (falling back to a standalone step in the rare
/// case that table has no other change in this diff).
pub fn diff_schema_steps_with_renames_and_fills(
    target: &SchemaDescriptor,
    current: &DbState,
    type_renames: &[(String, String, String, String)],
    col_renames: &[(String, String, String, String)],
    fills: &[(String, String, String, String)],
) -> Result<Vec<MigrationStep>, String> {
    let mut modified = current.clone();
    apply_renames(&mut modified, type_renames, col_renames);
    let check_renames = renamed_check_ops(target, &mut modified, type_renames);

    let mut fill_index: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for (module, table, col, _) in fills {
        fill_index
            .entry((module.clone(), table.clone()))
            .or_default()
            .insert(col.clone());
    }

    let mut steps = diff_inner(target, &modified, true, &fill_index)?;

    for (module, table, col, fill_expr) in fills {
        let fill_ops = vec![
            DiffOp {
                sql: format!(
                    "UPDATE {} SET {} = {} WHERE {} IS NULL;",
                    qn(module, table),
                    qi(col),
                    fill_expr,
                    qi(col)
                ),
                non_transactional: false,
            },
            DiffOp {
                sql: format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                    qn(module, table),
                    qi(col)
                ),
                non_transactional: false,
            },
        ];
        match steps
            .iter_mut()
            .find(|s| matches!(&s.op_key, OpKey::Table(m, t) if m == module && t == table))
        {
            Some(step) => step.ddl.extend(fill_ops),
            None => steps.push(MigrationStep {
                prompt: format!("did you {} {}?", Verb::Alter.as_str(), verbosename_type(module, table)),
                verb: Verb::Alter,
                object_desc: verbosename_type(module, table),
                ddl: fill_ops,
                required_input: vec![],
                op_key: OpKey::Table(module.clone(), table.clone()),
            }),
        }
    }

    for ((module, table), ops) in check_renames {
        match steps
            .iter_mut()
            .find(|s| matches!(&s.op_key, OpKey::Table(m, t) if *m == module && *t == table))
        {
            Some(step) => {
                step.ddl.splice(0..0, ops);
            }
            None => {
                let desc = verbosename_type(&module, &table);
                steps.push(MigrationStep {
                    prompt: format!("did you {} {desc}?", Verb::Alter.as_str()),
                    verb: Verb::Alter,
                    object_desc: desc,
                    ddl: ops,
                    required_input: vec![],
                    op_key: OpKey::Table(module, table),
                })
            }
        };
    }

    let renamed_names = renamed_type_name_ops(target, type_renames);
    if !renamed_names.is_empty() {
        let object_desc = "the type names stored for renamed types".to_string();
        steps.push(MigrationStep {
            prompt: format!("did you {} {object_desc}?", Verb::Alter.as_str()),
            verb: Verb::Alter,
            object_desc,
            ddl: renamed_names,
            required_input: vec![],
            op_key: OpKey::Table("_pylon".into(), "type names".into()),
        });
    }

    Ok(steps)
}

// ── Identifier helpers ────────────────────────────────────────────────────────

fn qi(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A name the generator gives a trigger function: an interface-link
/// (`_ifl_`) or interface-exclusive (`_excl_`) guard, or one ending in the
/// 8- or 12-digit hex hash every other generated trigger carries.
fn is_generated_trigger_function_name(name: &str) -> bool {
    if name.starts_with("_ifl_") || name.starts_with("_excl_") {
        return true;
    }
    match name.rsplit_once('_') {
        Some((prefix, hash)) => {
            !prefix.is_empty() && matches!(hash.len(), 8 | 12) && hash.chars().all(|c| c.is_ascii_hexdigit())
        }
        None => false,
    }
}

/// `name` as Postgres stores it: an identifier longer than 63 bytes is
/// silently cut there, on a character boundary. A generated constraint name
/// can run past that, and the database then holds a name the schema never
/// mentions.
fn pg_identifier(name: &str) -> &str {
    const MAX: usize = 63;
    if name.len() <= MAX {
        return name;
    }
    let mut end = MAX;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

fn same_identifier(a: &str, b: &str) -> bool {
    pg_identifier(a) == pg_identifier(b)
}

fn pg_schema(module: &str) -> String {
    if module == "default" {
        "\"public\"".into()
    } else {
        qi(module)
    }
}

/// The suffix a replacement type carries while the type it replaces still
/// exists. Two underscores, so it cannot collide with the `_t` a declared
/// named tuple's own name ends in.
const NEW_TYPE_SUFFIX: &str = "__new";

fn new_type_ref(t: &crate::schema::tuple_type::TupleType) -> String {
    crate::schema::tuple_type::type_ref(&t.module, &format!("{}{}", t.name, NEW_TYPE_SUFFIX))
}

/// `CREATE TYPE <name> AS (…)` for one tuple, under whatever name it is being
/// created as — its own, or its replacement's while a rebuild is in flight.
///
/// An attribute holding a type that is itself being rebuilt points at *that*
/// type's replacement: the type it names today is about to be dropped.
fn create_composite_sql(
    t: &crate::schema::tuple_type::TupleType,
    as_name: &str,
    rebuild: &HashSet<String>,
    all: &[(String, &crate::schema::tuple_type::TupleType)],
) -> String {
    let attributes: Vec<String> = t
        .attributes
        .iter()
        .map(|a| {
            let base = attribute_base_type(a);
            let pg_type = match rebuild.contains(base) {
                true => {
                    let replacement = all
                        .iter()
                        .find(|(tref, _)| tref == base)
                        .map(|(_, held)| new_type_ref(held))
                        .unwrap_or_else(|| base.to_string());
                    match a.pg_type.ends_with("[]") {
                        true => format!("{replacement}[]"),
                        false => replacement,
                    }
                }
                false => a.pg_type.clone(),
            };
            format!("{} {}", qi(&a.name), pg_type)
        })
        .collect();
    format!(
        "DO $$ BEGIN CREATE TYPE {} AS ({}); EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
        as_name,
        attributes.join(", ")
    )
}

/// An attribute's type with any array-ness stripped — what identifies the
/// type it refers to.
fn attribute_base_type(a: &crate::schema::tuple_type::TupleAttribute) -> &str {
    a.pg_type.strip_suffix("[]").unwrap_or(&a.pg_type)
}

/// Whether the database's composite type says something different from the
/// schema's. Attribute *order* counts: a tuple's members are read by
/// position.
fn composite_changed(t: &crate::schema::tuple_type::TupleType, existing: &DbComposite) -> bool {
    if t.attributes.len() != existing.attributes.len() {
        return true;
    }
    t.attributes
        .iter()
        .zip(&existing.attributes)
        .any(|(want, have)| want.name != have.name || pg_type_changed(&want.pg_type, &have.pg_type))
}

/// Every column whose type is a tuple's composite type, as
/// `(module, table, column, column type)`.
fn tuple_columns(target: &SchemaDescriptor) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for td in &target.types {
        if td.abstract_ {
            continue;
        }
        for p in &td.properties {
            if let Some(col_type) = crate::schema::tuple_type::property_column_type(p, &td.module) {
                out.push((td.module.clone(), td.table.clone(), p.name.clone(), col_type));
            }
        }
    }
    out
}

/// How a column becomes the composite type its tuple property now asks for.
///
/// No cast reaches it: jsonb has no cast to a composite, and a composite of
/// one shape has none to another. `_pylon.populate_tuple`/`populate_tuples`
/// do, reading the value as the object its member names already describe —
/// `to_jsonb` makes that object whatever the column holds today, so the same
/// expression converts a jsonb column written before tuples had types and a
/// composite column whose shape has since changed.
fn tuple_conversion_expr(col: &str, target_type: &str) -> String {
    match target_type.strip_suffix("[]") {
        Some(element) => format!("_pylon.populate_tuples(NULL::{element}, to_jsonb({}))", qi(col)),
        None => format!("_pylon.populate_tuple(NULL::{target_type}, to_jsonb({}))", qi(col)),
    }
}

/// Whether `pg_type` names one of the schema's own enums (or an array of one).
/// PostgreSQL will not cast between two enum types directly, so such a column
/// has to be converted through `text`.
fn enum_target(schema: &SchemaDescriptor, pg_type: &str) -> bool {
    let bare = pg_type.strip_suffix("[]").unwrap_or(pg_type);
    schema
        .enums
        .iter()
        .any(|e| bare == qn(&e.module, &e.name) || bare == qi(&e.name))
}

/// The suffix the enum being replaced is renamed to while its rebuild is in
/// flight. Renaming the old type *away* — rather than building the
/// replacement under a temporary name — is what lets everything else stay
/// oblivious: from the `CREATE TYPE` on, the type's real name is the new
/// one, so a composite, function or view rebuilt later in this same diff
/// binds to it without any of them needing to know a rebuild happened.
const OLD_ENUM_SUFFIX: &str = "__pylon_old";

/// Whether `existing` is a leading run of `target` — the one enum change
/// PostgreSQL can make in place, with `ALTER TYPE … ADD VALUE`.
///
/// Anything else (a member removed, or the same members in a new order)
/// needs the type rebuilt: there is no `DROP VALUE`, and `ADD VALUE`
/// appends, so declared order is only reachable by building the type afresh.
/// Order is part of the type's meaning, not cosmetic — `ORDER BY` on an enum
/// column sorts by `pg_enum.enumsortorder`.
fn enum_members_appended(existing: &[String], target: &[String]) -> bool {
    existing.len() <= target.len() && existing == &target[..existing.len()]
}

/// Every column whose type is `enum_ref` or an array of it, as
/// `(module, table, column, is_array)`.
fn enum_columns(target: &SchemaDescriptor, enum_ref: &str) -> Vec<(String, String, String, bool)> {
    let mut out = Vec::new();
    for td in &target.types {
        if td.abstract_ {
            continue;
        }
        for p in &td.properties {
            let base = p.pg_type.strip_suffix("[]").unwrap_or(&p.pg_type);
            if base == enum_ref {
                out.push((
                    td.module.clone(),
                    td.table.clone(),
                    p.name.clone(),
                    p.pg_type.ends_with("[]"),
                ));
            }
        }
    }
    out
}

/// How an enum column reaches the rebuilt type: through `text`, since
/// PostgreSQL has no enum-to-enum cast.
///
/// This is only the *default*. A row holding a member the new type no longer
/// has fails on it — `invalid input value for enum "X": "Membership"` — which
/// is the correct outcome for a mapping no schema can state: the migration
/// stops instead of inventing one. The interactive caller offers this as a
/// `RequiredInput` so the mapping can be supplied instead, e.g.
/// `CASE WHEN col::text = 'Membership' THEN 'Member' ELSE col::text END::T`.
///
/// Note for the array form: `ALTER COLUMN … TYPE … USING` rejects a subquery
/// outright ("cannot use subquery in transform expression"), so an override
/// cannot `unnest`/`array_agg` its way across the elements. `array_replace`
/// on the `text[]` is the subquery-free form, and nests for several values:
/// `array_replace(col::text[], 'Membership', 'Member')::T[]`.
fn enum_conversion_expr(col: &str, enum_ref: &str, is_array: bool) -> String {
    if is_array {
        format!("{}::text[]::{enum_ref}[]", qi(col))
    } else {
        format!("{}::text::{enum_ref}", qi(col))
    }
}

/// Whether a declared function names `enum_ref` in its *signature* — a
/// parameter or a scalar return.
///
/// Only the signature counts: that is all PostgreSQL records a dependency
/// for, and such a function blocks `DROP TYPE` on the old enum, so it has to
/// come down and be rebuilt. A body that merely mentions the type carries no
/// catalog dependency and keeps working against the rebuilt one (verified:
/// a `plpgsql` body casting to the type survives the rebuild untouched).
fn function_signature_names_type(fd: &crate::schema::FunctionDescriptor, enum_ref: &str) -> bool {
    let names = |t: &str| t.strip_suffix("[]").unwrap_or(t) == enum_ref;
    fd.params.iter().any(|p| names(&p.pg_type)) || (!fd.return_is_object && names(&fd.return_pg_type))
}

/// Rebuild one enum whose members were removed or reordered, returning the
/// statements, the conversion expressions the caller must resolve, and — when
/// a composite holds the enum — the `DROP TYPE` that has to wait for Phase
/// 3.6 to rebuild it.
///
/// PostgreSQL has no `ALTER TYPE … DROP VALUE`, and `ADD VALUE` only
/// appends, so the type is built afresh and every column carrying it is
/// converted across. The order below is not arbitrary; each step exists
/// because the database refuses the next one without it:
///
/// 1. **Views come down first.** "cannot alter type of a column used by a
///    view or rule" — an interface view selects the column straight out of
///    the implementor's table. Phases 10/10.5 put them back.
/// 2. **The old type is renamed away, and the new one takes the real name.**
///    This is the pivot the whole sequence turns on: everything rebuilt
///    after this point — the composites in Phase 3.6, the functions in
///    Phases 3.5/11, the views in Phase 10, every column DDL in Phase 4/5 —
///    spells this enum by its declared name, and so binds to the new type
///    with no special casing anywhere. Building the replacement under a
///    temporary name instead would bind all of them to the type about to be
///    dropped.
/// 3. **Functions depending on the renamed type are dropped**, by catalog
///    lookup rather than by reconstructing signatures: a Pylon function's
///    parameter list depends on whether its body reads a session global
///    (see `ir::GLOBALS_ARG`), so the name alone does not give the
///    signature `DROP FUNCTION` needs, and overloads would each need their
///    own. `pg_depend` already knows exactly which ones there are.
/// 4. **Each column drops its DEFAULT, converts, then takes the new
///    DEFAULT.** The drop is not optional: "default for column s cannot be
///    cast automatically to type …" fires before any view error, because
///    the old default is an expression of the old type.
/// 5. **The old type is dropped** once nothing points at it — immediately,
///    or after Phase 3.6 when a composite holds it.
///
/// Indexes, CHECK constraints and primary keys need no handling: `ALTER
/// COLUMN … TYPE` rebuilds and revalidates them itself (verified).
#[allow(clippy::too_many_arguments)]
fn emit_enum_rebuild(
    e: &crate::schema::EnumDescriptor,
    enum_ref: &str,
    columns: &[(String, String, String, bool)],
    target: &SchemaDescriptor,
    target_views: &[crate::export::GeneratedView],
    existing_views: &HashMap<(&str, &str), &str>,
    defer_drop: bool,
    torn_down_views: &mut HashSet<(String, String)>,
    torn_down_functions: &mut HashSet<(String, String)>,
    cur_tables: &HashMap<(&str, &str), &DbTable>,
    dropped_checks: &mut HashSet<(String, String, String)>,
) -> (Vec<DiffOp>, Vec<RequiredInput>, Option<String>) {
    let mut ops: Vec<DiffOp> = Vec::new();
    let mut inputs: Vec<RequiredInput> = Vec::new();
    let old_ref = qn(&e.module, &format!("{}{}", e.name, OLD_ENUM_SUFFIX));

    // 1. views over every table holding one of these columns
    let mut seen_tables: HashSet<(&str, &str)> = HashSet::new();
    let mut tables: Vec<(&str, &str)> = Vec::new();
    for (module, table, _, _) in columns {
        if !seen_tables.insert((module.as_str(), table.as_str())) {
            continue;
        }
        tables.push((module.as_str(), table.as_str()));
        ops.extend(view_teardown(
            target_views,
            existing_views,
            module,
            table,
            torn_down_views,
        ));
    }

    // 2. the rename, then the replacement under the declared name
    push_tx(
        &mut ops,
        format!(
            "ALTER TYPE {enum_ref} RENAME TO {};",
            qi(&format!("{}{}", e.name, OLD_ENUM_SUFFIX))
        ),
    );
    let members: Vec<String> = e
        .members
        .iter()
        .map(|m| format!("'{}'", m.replace('\'', "''")))
        .collect();
    push_tx(
        &mut ops,
        format!("CREATE TYPE {enum_ref} AS ENUM ({});", members.join(", ")),
    );

    // 3. functions whose signature carried the type
    for fd in &target.functions {
        if function_signature_names_type(fd, enum_ref) {
            torn_down_functions.insert((fd.module.clone(), fd.name.clone()));
        }
    }
    push_tx(
        &mut ops,
        format!(
            "DO $$ DECLARE r record; BEGIN \
             FOR r IN SELECT p.oid::regprocedure AS sig FROM pg_depend d \
             JOIN pg_proc p ON p.oid = d.objid \
             WHERE d.refobjid = '{old_ref}'::regtype AND d.classid = 'pg_proc'::regclass \
             LOOP EXECUTE 'DROP FUNCTION ' || r.sig || ' CASCADE'; END LOOP; END $$;"
        ),
    );

    // 4. the checks on those tables, which the column type changes below
    //    would otherwise re-validate against the rebuilt type — see
    //    `drop_generated_checks`. A predicate over an enum is bound to the
    //    type it was written against, which step 2 has just renamed away.
    for (module, table) in &tables {
        if let Some(existing) = cur_tables.get(&(*module, *table)) {
            drop_generated_checks(module, table, existing, &mut ops, dropped_checks);
        }
    }

    // 5. the columns
    for (module, table, column, is_array) in columns {
        let table_ref = qn(module, table);
        push_tx(
            &mut ops,
            format!("ALTER TABLE {table_ref} ALTER COLUMN {} DROP DEFAULT;", qi(column)),
        );
        let placeholder = format!("enum_cast__{module}__{table}__{column}");
        let col_type = if *is_array {
            format!("{enum_ref}[]")
        } else {
            enum_ref.to_string()
        };
        push_tx(
            &mut ops,
            format!(
                "ALTER TABLE {table_ref} ALTER COLUMN {} TYPE {col_type} USING \\({placeholder});",
                qi(column)
            ),
        );
        let owner = target
            .types
            .iter()
            .find(|td| td.module == *module && td.table == *table);
        inputs.push(RequiredInput {
            placeholder: placeholder.clone(),
            prompt: format!(
                "Please specify how property '{column}' converts to the rebuilt scalar type '{}::{}'",
                e.module, e.name
            ),
            default_expr: enum_conversion_expr(column, enum_ref, *is_array),
            type_name: match owner {
                Some(td) => format!("{}::{}", td.module, td.name),
                None => format!("{module}::{table}"),
            },
        });
        // The new DEFAULT, from the declaration rather than from what the
        // column had: a rebuild is also the moment a default naming a dropped
        // member would have to change.
        if let Some(prop) = owner.and_then(|td| td.properties.iter().find(|p| p.name == *column))
            && let Some(default) = resolve_default(prop, target)
        {
            push_tx(
                &mut ops,
                format!(
                    "ALTER TABLE {table_ref} ALTER COLUMN {} SET DEFAULT {default};",
                    qi(column)
                ),
            );
        }
    }

    // 6. the old type
    let drop_sql = format!("DROP TYPE {old_ref};");
    if defer_drop {
        (ops, inputs, Some(drop_sql))
    } else {
        push_tx(&mut ops, drop_sql);
        (ops, inputs, None)
    }
}

fn qn(schema: &str, name: &str) -> String {
    format!("{}.{}", pg_schema(schema), qi(name))
}

// ── Topological sort (referenced types before referencing) ────────────────────

/// Referenced types before referencing ones, best-effort.
///
/// **A cycle here is not an error.** `emit_create_table` emits plain `uuid`
/// link columns with no `REFERENCES` clause — every FK is added afterwards, in
/// Phase 6, once all the tables exist — so no link actually constrains
/// creation order, and a cycle of them constrains nothing either. This used to
/// reject any back-edge, which failed on perfectly ordinary shapes: a
/// self-referencing optional link (`WorkflowAction.parent -> WorkflowAction`,
/// `QuestionnaireChapter.parent -> QuestionnaireChapter`) is a tree, not an
/// impossibility. The cycle that *is* impossible — one made of *required*
/// links, which no INSERT could ever satisfy — is rejected by the schema
/// walker at `pylon.finalize()` time, with a message naming the cycle and how
/// to break it. Back-edges are simply skipped, leaving the ordering a hint.
fn topo_sort_types(types: &[TypeDescriptor], polymorphic: &HashSet<String>) -> Vec<usize> {
    let idx_of: HashMap<String, usize> = types
        .iter()
        .enumerate()
        .map(|(i, t)| (format!("{}::{}", t.module, t.name), i))
        .collect();

    // Three-colour DFS: 0=unvisited, 1=in current path (gray), 2=done (black).
    let mut colour = vec![0u8; types.len()];
    let mut order: Vec<usize> = Vec::with_capacity(types.len());

    fn visit(
        i: usize,
        types: &[TypeDescriptor],
        idx_of: &HashMap<String, usize>,
        polymorphic: &HashSet<String>,
        colour: &mut Vec<u8>,
        order: &mut Vec<usize>,
    ) {
        if colour[i] != 0 {
            return; // already done, or a back-edge we are deliberately ignoring
        }
        colour[i] = 1;
        // Multilinks — and junction-backed single links, stored the same way —
        // keep their columns on the junction table, and a link to an interface
        // gets no FK at all, so none of those order anything either.
        for l in &types[i].links {
            if l.is_junction_backed() || polymorphic.contains(&l.target) {
                continue;
            }
            if let Some(&dep) = idx_of.get(&l.target) {
                visit(dep, types, idx_of, polymorphic, colour, order);
            }
        }
        colour[i] = 2;
        order.push(i);
    }

    for i in 0..types.len() {
        visit(i, types, &idx_of, polymorphic, &mut colour, &mut order);
    }
    order
}

/// A property's actual DDL column type: its own registered-scalar DOMAIN
/// name when it has one (`column_type`), else its plain `pg_type` (with the
/// `__nt__:` nominal-tuple marker resolved to `jsonb`).
fn col_type_str(p: &crate::schema::PropertyDescriptor, owner_module: &str) -> String {
    crate::schema::column_ddl_type(p, owner_module)
}

/// Maps a Pylon-internal base `pg_type` spelling to PostgreSQL's own
/// canonical `format_type()` display name (`int8` -> `bigint`, etc.), so a
/// freshly-introspected `DbColumn.pg_type` can be compared against a
/// target schema's type without every alias spelling looking like drift.
/// Recurses into array element types (`int8[]` -> `bigint[]`).
fn canonical_pg_type(pg_type: &str) -> String {
    if let Some(elem) = pg_type.strip_suffix("[]") {
        return format!("{}[]", canonical_pg_type(elem));
    }
    match pg_type {
        "int2" => "smallint",
        "int4" => "integer",
        "int8" => "bigint",
        "float4" => "real",
        "float8" => "double precision",
        "timestamptz" => "timestamp with time zone",
        "timestamp" => "timestamp without time zone",
        "time" => "time without time zone",
        other => other,
    }
    .to_string()
}

/// The bare (unqualified, unquoted) identifier at the end of a possibly
/// schema-qualified, possibly-quoted PostgreSQL type reference — e.g.
/// `"public"."Gender"`, `public."Gender"`, and `"Gender"` all yield
/// `Gender`. `format_type()` omits the schema qualifier whenever it's on
/// `search_path` (which a live column's introspected type always is, but
/// Pylon's own qualified references never bother checking), so comparing
/// only this trailing segment is what lets a domain/enum-typed column's
/// *type itself* changing be distinguished from a same-domain column that
/// merely looks unqualified.
fn bare_type_name(pg_type: &str) -> &str {
    pg_type.rsplit('.').next().unwrap_or(pg_type).trim_matches('"')
}

/// Whether a property's own DDL column type (`col_type_str`'s output —
/// either a registered scalar's schema-qualified DOMAIN reference or a
/// plain base type) actually differs from a live column's introspected
/// `format_type()` string, warranting `ALTER COLUMN ... TYPE`.
fn pg_type_changed(target: &str, current: &str) -> bool {
    if target.starts_with('"') {
        bare_type_name(target) != bare_type_name(current)
    } else {
        canonical_pg_type(target) != canonical_pg_type(current)
    }
}

// ── Core diff implementation ──────────────────────────────────────────────────

fn diff_inner(
    target: &SchemaDescriptor,
    current: &DbState,
    for_migration: bool,
    fill_index: &HashMap<(String, String), HashSet<String>>,
) -> Result<Vec<MigrationStep>, String> {
    let mut steps = StepBuilder::new();

    // Everything below diffs against the state these moves leave behind.
    let scalar_moves = detect_scalar_moves(target, current);
    let relocated;
    let current: &DbState = if scalar_moves.is_empty() {
        current
    } else {
        relocated = relocate_scalars(current, &scalar_moves);
        &relocated
    };

    let cur_schemas: HashSet<&str> = current.schemas.iter().map(|s| s.as_str()).collect();
    let cur_tables: HashMap<(&str, &str), &DbTable> = current
        .tables
        .iter()
        .map(|t| ((t.schema.as_str(), t.name.as_str()), t))
        .collect();
    let cur_enums: HashMap<(&str, &str), &DbEnum> = current
        .enums
        .iter()
        .map(|e| ((e.schema.as_str(), e.name.as_str()), e))
        .collect();
    let cur_domains: HashSet<(&str, &str)> = current
        .domains
        .iter()
        .map(|d| (d.schema.as_str(), d.name.as_str()))
        .collect();
    let cur_composites: HashMap<(&str, &str), &DbComposite> = current
        .composites
        .iter()
        .map(|c| ((c.schema.as_str(), c.name.as_str()), c))
        .collect();
    let cur_sequences: HashSet<(&str, &str)> = current
        .sequences
        .iter()
        .map(|s| (s.schema.as_str(), s.name.as_str()))
        .collect();
    let cur_views: HashMap<(&str, &str), &str> = current
        .views
        .iter()
        .map(|v| ((v.schema.as_str(), v.name.as_str()), v.body_hash.as_str()))
        .collect();
    let cur_functions: HashMap<(&str, &str), &str> = current
        .functions
        .iter()
        .map(|f| ((f.schema.as_str(), f.name.as_str()), f.body_hash.as_str()))
        .collect();

    let type_map: HashMap<String, (&str, &str)> = target
        .types
        .iter()
        .map(|t| {
            (
                format!("{}::{}", t.module, t.name),
                (t.module.as_str(), t.table.as_str()),
            )
        })
        .collect();
    let polymorphic = crate::export::polymorphic_types(target);
    // Every view this schema wants, with the implementor relations each one
    // reads — Phases 10/10.5 create them, Phase 3.9 and the table phases
    // take the ones in the way down first.
    let target_generated_views = crate::export::generated_views(target);

    // Every kind of top-level declaration can live in a module of its own,
    // including one with no types/scalars/enums at all (see the matching
    // comment on `export::emit_schemas`, which had the same gap — a
    // function/global/alias-only module's own CREATE SCHEMA step was never
    // generated, so its first CREATE FUNCTION/etc. failed outright).
    let mut target_schemas: HashSet<String> = HashSet::new();
    for t in &target.types {
        target_schemas.insert(t.module.clone());
    }
    for e in &target.enums {
        target_schemas.insert(e.module.clone());
    }
    for s in &target.scalars {
        target_schemas.insert(s.module.clone());
    }
    for nt in &target.named_tuples {
        target_schemas.insert(nt.module.clone());
    }
    for f in &target.functions {
        target_schemas.insert(f.module.clone());
    }
    for g in &target.globals {
        target_schemas.insert(g.module.clone());
    }
    for a in &target.aliases {
        target_schemas.insert(a.module.clone());
    }

    // ── Phase 1: modules ─────────────────────────────────────────────────────
    for module in &target_schemas {
        if module == "default" {
            continue;
        } // public always exists
        if !cur_schemas.contains(module.as_str()) {
            steps.push(
                OpKey::Module(module.clone()),
                Verb::Create,
                verbosename_module(module),
                DiffOp {
                    sql: format!("CREATE SCHEMA IF NOT EXISTS {};", pg_schema(module)),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 1.5: enums and custom scalars moved or renamed ─────────────────
    // Renamed in the old module first, then moved: the new name is the one
    // that has to be free where the type ends up.
    for m in &scalar_moves {
        let kind = if m.is_enum { "TYPE" } else { "DOMAIN" };
        let mut ops: Vec<DiffOp> = Vec::new();
        if m.old_name != m.new_name {
            push_tx(
                &mut ops,
                format!(
                    "ALTER {kind} {} RENAME TO {};",
                    qn(&m.old_module, &m.old_name),
                    qi(&m.new_name)
                ),
            );
        }
        if m.old_module != m.new_module {
            push_tx(
                &mut ops,
                format!(
                    "ALTER {kind} {} SET SCHEMA {};",
                    qn(&m.old_module, &m.new_name),
                    pg_schema(&m.new_module)
                ),
            );
        }
        if m.sequence {
            push_tx(
                &mut ops,
                format!(
                    "ALTER SEQUENCE {} SET SCHEMA {};",
                    qn(&m.old_module, &format!("{}_seq", m.old_name)),
                    pg_schema(&m.new_module)
                ),
            );
        }
        steps.extend(
            OpKey::Scalar(m.new_module.clone(), m.new_name.clone()),
            Verb::Rename,
            format!(
                "{} to '{}::{}'",
                verbosename_scalar(&m.old_module, &m.old_name),
                m.new_module,
                m.new_name
            ),
            ops,
        );
    }

    // Composite types this schema wants. Needed as early as Phase 2.2, which
    // has to know whether a composite holds an enum it is about to rebuild;
    // Phase 3.6 does the rebuilding and reuses both of these as-is.
    let target_tuples = target_tuple_types(target);
    let target_tuple_refs: Vec<(String, &crate::schema::tuple_type::TupleType)> = target_tuples
        .iter()
        .map(|t| (crate::schema::tuple_type::type_ref(&t.module, &t.name), t))
        .collect();

    // Interface views taken down to get at a column underneath them — by a
    // table phase that drops or retypes one, or by an enum rebuild that
    // retypes one. Phases 10/10.5 have to rebuild every one of these even
    // when its own definition is unchanged — otherwise the migration leaves
    // the interface without a relation at all.
    let mut torn_down_views: HashSet<(String, String)> = HashSet::new();
    // The same problem one object over: a function with a rebuilt enum in
    // its signature has to be dropped before the old type can go, and
    // Phases 3.5/11 only re-emit a function whose DDL hash changed — which a
    // rebuild does not change. Without this the migration would drop a
    // function and never put it back.
    let mut torn_down_functions: HashSet<(String, String)> = HashSet::new();
    // Composites Phase 3.6 must rebuild even though their own declaration is
    // unchanged, and the `DROP TYPE`s that have to wait until it has.
    let mut forced_composite_rebuilds: HashSet<String> = HashSet::new();
    let mut deferred_enum_drops: Vec<String> = Vec::new();
    // CHECK constraints a column type change had to take off the table ahead
    // of itself — see `drop_generated_checks`. Phase 6c re-adds the ones the
    // schema still declares (it would otherwise see them in the introspected
    // state and skip them), and Phase 11.9 leaves them alone.
    let mut dropped_checks: HashSet<(String, String, String)> = HashSet::new();

    // ── Phase 2: enums (described as "scalar type", matching how a custom
    // scalar domain is described — see `verbosename_scalar`) ─────────────────
    let mut enum_rebuilds: Vec<&crate::schema::EnumDescriptor> = Vec::new();
    for e in &target.enums {
        match cur_enums.get(&(e.module.as_str(), e.name.as_str())) {
            None => {
                let members: Vec<String> = e
                    .members
                    .iter()
                    .map(|m| format!("'{}'", m.replace('\'', "''")))
                    .collect();
                steps.push(
                    OpKey::Scalar(e.module.clone(), e.name.clone()),
                    Verb::Create,
                    verbosename_scalar(&e.module, &e.name),
                    DiffOp {
                        sql: format!(
                            "DO $$ BEGIN CREATE TYPE {}.{} AS ENUM ({}); \
                         EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
                            pg_schema(&e.module),
                            qi(&e.name),
                            members.join(", ")
                        ),
                        non_transactional: false,
                    },
                );
            }
            // Appending is the one change PostgreSQL makes in place.
            Some(existing) if enum_members_appended(&existing.members, &e.members) => {
                for member in &e.members[existing.members.len()..] {
                    steps.push(
                        OpKey::Scalar(e.module.clone(), e.name.clone()),
                        Verb::Alter,
                        verbosename_scalar(&e.module, &e.name),
                        DiffOp {
                            sql: format!(
                                "ALTER TYPE {}.{} ADD VALUE IF NOT EXISTS '{}';",
                                pg_schema(&e.module),
                                qi(&e.name),
                                member.replace('\'', "''")
                            ),
                            non_transactional: false,
                        },
                    );
                }
            }
            // A member removed, or the members reordered: the type has to be
            // rebuilt. See `emit_enum_rebuild`.
            Some(_) => enum_rebuilds.push(e),
        }
    }

    // ── Phase 2.2: rebuild enums that lost a member or changed order ─────────
    for e in enum_rebuilds {
        let enum_ref = qn(&e.module, &e.name);
        let columns = enum_columns(target, &enum_ref);

        // A composite holding this enum spells the attribute with the enum's
        // own name, which does not change across a rebuild — so
        // `composite_changed` sees nothing and Phase 3.6 would leave the
        // attribute pointing at the type about to be dropped. Force those
        // rebuilds, and hold this enum's `DROP TYPE` back until after them.
        //
        // Only composites the database actually has: one this diff is about to
        // create cannot be holding the old type, and forcing it would have
        // Phase 3.6 build it under a replacement name that nothing renames.
        let held_by: Vec<String> = target_tuple_refs
            .iter()
            .filter(|(_, t)| {
                cur_composites.contains_key(&(t.module.as_str(), t.name.as_str()))
                    && t.attributes.iter().any(|a| attribute_base_type(a) == enum_ref)
            })
            .map(|(tref, _)| tref.clone())
            .collect();

        let (ops, inputs, deferred_drop) = emit_enum_rebuild(
            e,
            &enum_ref,
            &columns,
            target,
            &target_generated_views,
            &cur_views,
            !held_by.is_empty(),
            &mut torn_down_views,
            &mut torn_down_functions,
            &cur_tables,
            &mut dropped_checks,
        );
        forced_composite_rebuilds.extend(held_by);
        if let Some(sql) = deferred_drop {
            deferred_enum_drops.push(sql);
        }
        steps.extend_with_input(
            OpKey::Scalar(e.module.clone(), e.name.clone()),
            Verb::Alter,
            verbosename_scalar(&e.module, &e.name),
            ops,
            inputs,
        );
    }

    // ── Phase 2.5: sequences (for sequence scalars — folded into the same
    // scalar's step, see `OpKey::Scalar`'s doc comment) ──────────────────────
    for s in &target.scalars {
        if s.is_sequence {
            let seq_name = format!("{}_seq", s.name);
            if !cur_sequences.contains(&(s.module.as_str(), seq_name.as_str())) {
                let verb = if cur_domains.contains(&(s.module.as_str(), s.name.as_str())) {
                    Verb::Alter
                } else {
                    Verb::Create
                };
                steps.push(
                    OpKey::Scalar(s.module.clone(), s.name.clone()),
                    verb,
                    verbosename_scalar(&s.module, &s.name),
                    DiffOp {
                        sql: format!(
                            "CREATE SEQUENCE IF NOT EXISTS {}.{};",
                            pg_schema(&s.module),
                            qi(&seq_name)
                        ),
                        non_transactional: false,
                    },
                );
            }
        }
    }

    // ── Phase 3: custom scalar domains ───────────────────────────────────────
    for s in &target.scalars {
        if !cur_domains.contains(&(s.module.as_str(), s.name.as_str())) {
            let check_clause = crate::export::scalar_check_clauses(target, &s.module, &s.name);
            steps.push(
                OpKey::Scalar(s.module.clone(), s.name.clone()),
                Verb::Create,
                verbosename_scalar(&s.module, &s.name),
                DiffOp {
                    sql: format!(
                        "DO $do$ BEGIN CREATE DOMAIN {}.{} AS {}{}; \
                     EXCEPTION WHEN duplicate_object THEN NULL; END $do$;",
                        pg_schema(&s.module),
                        qi(&s.name),
                        s.pg_type,
                        check_clause
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 3.2: a existing domain's own CHECK constraints ─────────────────
    // `CREATE DOMAIN` runs once and never again, so without this an edited
    // `MaxLen`/`Regexp` on a custom scalar reached a fresh database and no
    // other. Pylon owns the domain outright, so any constraint on it that the
    // schema no longer names is one of its own leftovers.
    let expected_domain_checks = crate::export::scalar_check_constraints(target);
    for cur_domain in &current.domains {
        if !target
            .scalars
            .iter()
            .any(|s| s.module == cur_domain.schema && s.name == cur_domain.name)
        {
            continue; // the domain itself is going, or is not Pylon's
        }
        let wanted: Vec<&(String, String, String, String)> = expected_domain_checks
            .iter()
            .filter(|(module, name, _, _)| *module == cur_domain.schema && *name == cur_domain.name)
            .collect();
        let domain = format!("{}.{}", pg_schema(&cur_domain.schema), qi(&cur_domain.name));
        let unchanged = wanted.len() == cur_domain.checks.len()
            && wanted
                .iter()
                .all(|(_, _, cname, _)| cur_domain.checks.iter().any(|name| same_identifier(name, cname)));
        if unchanged {
            continue;
        }
        let mut local: Vec<DiffOp> = Vec::new();
        // Clear the whole set rather than diffing it by name: Postgres names a
        // domain's inline constraints itself (`EmailAddress_check1`), so a
        // schema-derived baseline can never say what is actually there. Pylon
        // owns the domain, so reconciling all of it is safe and reproducible.
        push_tx(
            &mut local,
            format!(
                "DO $do$ DECLARE existing record; BEGIN                  FOR existing IN SELECT conname FROM pg_constraint                  WHERE contypid = '{domain}'::regtype AND contype = 'c' LOOP                  EXECUTE format('ALTER DOMAIN {domain} DROP CONSTRAINT %I', existing.conname);                  END LOOP; END $do$;"
            ),
        );
        for (_, _, cname, expr) in wanted {
            push_tx(
                &mut local,
                format!("ALTER DOMAIN {} ADD CONSTRAINT {} CHECK ({});", domain, qi(cname), expr),
            );
        }
        if !local.is_empty() {
            steps.extend(
                OpKey::Scalar(cur_domain.schema.clone(), cur_domain.name.clone()),
                Verb::Alter,
                verbosename_scalar(&cur_domain.schema, &cur_domain.name),
                local,
            );
        }
    }

    // ── Phase 3.6: composite types for tuples (before tables, which declare
    // columns of them) ───────────────────────────────────────────────────────
    let tuple_refs: &[(String, &crate::schema::tuple_type::TupleType)] = &target_tuple_refs;

    // A type the database doesn't have yet is simply created. One it has with
    // different attributes has to be *rebuilt*: PostgreSQL can append and
    // drop attributes but cannot insert one in the middle, and a tuple's
    // members are read by position, so attribute order is part of the type.
    let mut rebuild: HashSet<String> = HashSet::new();
    for (tref, t) in tuple_refs {
        match cur_composites.get(&(t.module.as_str(), t.name.as_str())) {
            None => steps.push(
                OpKey::TupleType(t.module.clone(), t.name.clone()),
                Verb::Create,
                verbosename_tuple_type(t),
                DiffOp {
                    sql: create_composite_sql(t, tref, &rebuild, tuple_refs),
                    non_transactional: false,
                },
            ),
            Some(existing) if composite_changed(t, existing) => {
                rebuild.insert(tref.clone());
            }
            Some(_) => {}
        }
    }
    // The ones Phase 2.2 forced. A composite whose attribute is an enum being
    // rebuilt reads as unchanged above — the attribute names the enum, and
    // that name is the same on both sides of a rebuild — but still points at
    // the type the rebuild is about to drop. Added after the loop, not as its
    // seed, so that a composite being *created* here is unaffected: it does
    // not exist yet, so it cannot be holding the old enum.
    rebuild.extend(forced_composite_rebuilds);
    // A type holding a rebuilt one is rebuilt too: its attribute points at
    // the type that is about to be dropped, so it cannot outlive it.
    loop {
        let grown: Vec<String> = tuple_refs
            .iter()
            .filter(|(tref, t)| {
                !rebuild.contains(tref)
                    && cur_composites.contains_key(&(t.module.as_str(), t.name.as_str()))
                    && t.attributes.iter().any(|a| rebuild.contains(attribute_base_type(a)))
            })
            .map(|(tref, _)| tref.clone())
            .collect();
        if grown.is_empty() {
            break;
        }
        rebuild.extend(grown);
    }

    if !rebuild.is_empty() {
        // One step for the whole set, because the sequence is one piece of
        // work: every replacement type has to exist before any column moves
        // to it, and every column has to have moved before any old type can
        // be dropped. Split per type, a nested type's drop would be ordered
        // before the type holding it had been rebuilt at all.
        let rebuilt: Vec<(&String, &crate::schema::tuple_type::TupleType)> = tuple_refs
            .iter()
            .filter(|(tref, _)| rebuild.contains(tref))
            .map(|(tref, t)| (tref, *t))
            .collect();
        let mut ops: Vec<DiffOp> = Vec::new();
        // 1. the replacements, in dependency order, each referring to the
        //    replacements of anything it holds.
        for (_, t) in &rebuilt {
            push_tx(
                &mut ops,
                create_composite_sql(t, &new_type_ref(t), &rebuild, tuple_refs),
            );
        }
        // 2. every column that holds one of them.
        for (module, table, column, col_type) in tuple_columns(target) {
            let base = col_type.strip_suffix("[]").unwrap_or(&col_type);
            if !rebuild.contains(base) {
                continue;
            }
            let Some((_, t)) = tuple_refs.iter().find(|(tref, _)| tref == base) else {
                continue;
            };
            let new_base = new_type_ref(t);
            let new_type = if col_type.ends_with("[]") {
                format!("{new_base}[]")
            } else {
                new_base
            };
            push_tx(
                &mut ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} TYPE {} USING {};",
                    qn(&module, &table),
                    qi(&column),
                    new_type,
                    tuple_conversion_expr(&column, &new_type),
                ),
            );
        }
        // 3. the old types, innermost last — a type holding another cannot be
        //    dropped after it.
        for (tref, _) in rebuilt.iter().rev() {
            push_tx(&mut ops, format!("DROP TYPE {};", tref));
        }
        // 4. the replacements take the names. A column refers to its type by
        //    OID, so renaming moves nothing.
        for (_, t) in &rebuilt {
            push_tx(
                &mut ops,
                format!("ALTER TYPE {} RENAME TO {};", new_type_ref(t), qi(&t.name)),
            );
        }
        // 5. an enum rebuild that was waiting on this: its old type could not
        //    be dropped while a composite attribute still pointed at it.
        for sql in deferred_enum_drops.drain(..) {
            push_tx(&mut ops, sql);
        }
        let described: Vec<String> = rebuilt.iter().map(|(_, t)| verbosename_tuple_type(t)).collect();
        steps.extend(OpKey::TupleTypeRebuild, Verb::Alter, described.join(", "), ops);
    }
    // A deferred drop with no composite rebuild to attach to would leave the
    // renamed-away type behind, which the next diff would then try to drop as
    // a stray. Phase 2.2 only defers when it has forced a rebuild, so this is
    // unreachable — but silently leaking the type would be the worst way to
    // find out otherwise.
    if !deferred_enum_drops.is_empty() {
        return Err(format!(
            "internal error: {} enum type drop(s) were deferred to the composite-type \
             rebuild, which did not run",
            deferred_enum_drops.len()
        ));
    }

    // ── Phase 3.5: scalar functions (before tables — table DEFAULTs may call them) ──
    let scalar_fn_ddls = crate::export::scalar_function_ddl_with_names(target).map_err(|e| e.to_string())?;
    for (module, name, ddl) in scalar_fn_ddls {
        let emit = if for_migration {
            let hash = ddl_hash(&ddl);
            torn_down_functions.contains(&(module.clone(), name.clone()))
                || cur_functions
                    .get(&(module.as_str(), name.as_str()))
                    .map(|&h| h != hash)
                    .unwrap_or(true)
        } else {
            true
        };
        if emit {
            let verb = if cur_functions.contains_key(&(module.as_str(), name.as_str())) {
                Verb::Alter
            } else {
                Verb::Create
            };
            steps.push(
                OpKey::Function(module.clone(), name.clone()),
                verb,
                verbosename_function(&module, &name),
                DiffOp {
                    sql: crate::export::with_body_check_deferred(&ddl),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 3.9: drop views the schema no longer declares ──────────────────
    // An interface demoted to a mixin, or one whose junction-backed exclusive
    // link is gone, leaves a view nothing recreates — the same reasoning
    // Phase 12 applies to a table the schema stopped declaring.
    //
    // Ahead of the table phases rather than after them (where this used to
    // sit, as Phase 10.6) because such a view is often the very thing
    // blocking the table work: it still selects columns the implementors are
    // about to drop, and Postgres refuses to drop a column a view depends
    // on. Nothing recreates these, so taking them down early costs nothing.
    let target_views: HashSet<(&str, &str)> = target_generated_views
        .iter()
        .map(|v| (v.module.as_str(), v.name.as_str()))
        .collect();
    for view in &current.views {
        if !target_views.contains(&(view.schema.as_str(), view.name.as_str())) {
            steps.push(
                OpKey::View(view.schema.clone(), view.name.clone()),
                Verb::Drop,
                verbosename_interface(&view.schema, &view.name),
                DiffOp {
                    sql: format!("DROP VIEW IF EXISTS {};", qn(&view.schema, &view.name)),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 4 & 5: tables (create new or alter existing) ───────────────────
    let sort_order = topo_sort_types(&target.types, &polymorphic);

    // Track which tables are created in this diff (needed for CONCURRENTLY decision).
    let mut new_tables: HashSet<(String, String)> = HashSet::new();

    for &i in &sort_order {
        let td = &target.types[i];
        if td.abstract_ || td.junction {
            continue;
        }
        let key = (td.module.as_str(), td.table.as_str());
        match cur_tables.get(&key) {
            None => {
                let mut local: Vec<DiffOp> = Vec::new();
                emit_create_table(td, target, &mut local);
                steps.extend(
                    OpKey::Table(td.module.clone(), td.table.clone()),
                    Verb::Create,
                    verbosename_type(&td.module, &td.name),
                    local,
                );
                new_tables.insert((td.module.clone(), td.table.clone()));
            }
            Some(existing) => {
                let fill_cols = fill_index
                    .get(&(td.module.clone(), td.table.clone()))
                    .cloned()
                    .unwrap_or_default();
                let mut local: Vec<DiffOp> = Vec::new();
                let mut inputs: Vec<RequiredInput> = Vec::new();
                let blocks_views = emit_column_diff(
                    td,
                    existing,
                    &mut local,
                    for_migration,
                    &fill_cols,
                    target,
                    &mut inputs,
                    &mut dropped_checks,
                );
                if blocks_views {
                    let teardown = view_teardown(
                        &target_generated_views,
                        &cur_views,
                        &td.module,
                        &td.table,
                        &mut torn_down_views,
                    );
                    // At the head of this table's own statements: the
                    // blocked changes are interleaved with the harmless
                    // ones, so the teardown has to precede all of them.
                    local.splice(0..0, teardown);
                }
                steps.extend_with_input(
                    OpKey::Table(td.module.clone(), td.table.clone()),
                    Verb::Alter,
                    verbosename_type(&td.module, &td.name),
                    local,
                    inputs,
                );
            }
        }
    }

    // ── Phase 6: FK constraints for new and existing tables (folded into the
    // same table step) ────────────────────────────────────────────────────────
    // Must run for brand-new tables too (`emit_create_table` only emits plain
    // `uuid` link columns, never a `REFERENCES` clause) — a table absent from
    // `cur_tables` still needs every one of its FKs added, just against an
    // empty "already has" set instead of an introspected one.
    for &i in &sort_order {
        let td = &target.types[i];
        if td.abstract_ || td.junction {
            continue;
        }
        let existing = cur_tables.get(&(td.module.as_str(), td.table.as_str())).copied();
        let verb = if new_tables.contains(&(td.module.clone(), td.table.clone())) {
            Verb::Create
        } else {
            Verb::Alter
        };
        let mut local: Vec<DiffOp> = Vec::new();
        emit_fk_diff(td, existing, &type_map, &polymorphic, &mut local);
        steps.extend(
            OpKey::ForeignKey(td.module.clone(), td.table.clone()),
            verb,
            verbosename_type(&td.module, &td.name),
            local,
        );
    }

    // ── Phase 6b: junction target FKs ─────────────────────────────────────────
    // Keyed by the junction table rather than its owner, so these land in a
    // step of their own after every `CREATE TABLE` — the target of a junction
    // is an unrelated type whose table the owner's own step cannot depend on.
    for (jt_module, jt_name, cname, ddl) in crate::export::junction_fk_constraints(target, &type_map) {
        let already_there = cur_tables
            .get(&(jt_module.as_str(), jt_name.as_str()))
            .map(|t| t.foreign_keys.iter().any(|fk| fk.constraint_name == cname))
            .unwrap_or(false);
        if already_there {
            continue;
        }
        let verb = if cur_tables.contains_key(&(jt_module.as_str(), jt_name.as_str())) {
            Verb::Alter
        } else {
            Verb::Create
        };
        let mut local: Vec<DiffOp> = Vec::new();
        push_tx(&mut local, ddl);
        steps.extend(
            OpKey::ForeignKey(jt_module.clone(), jt_name.clone()),
            verb,
            format!("link table '{}.{}'", jt_module, jt_name),
            local,
        );
    }

    // ── Phase 6c: CHECK constraints ───────────────────────────────────────────
    // This phase did not exist. `export_schema` emitted every CHECK the schema
    // implies and the migration path emitted none, so `pylon migration apply`
    // produced databases with no `MaxLen`/`MinValue`/`Regexp`/`OneOf`/
    // `Expression` enforcement at all — a 200-character value went straight
    // into a `MaxLen(24)` column.
    for (module, table, cname, ddl) in crate::export::check_constraints(target).map_err(|e| e.to_string())? {
        // One a column type change dropped is in the introspected state but
        // no longer in the database by the time this step runs, so it counts
        // as missing (see `drop_generated_checks`).
        let already_there = cur_tables
            .get(&(module.as_str(), table.as_str()))
            .map(|t| t.checks.iter().any(|c| same_identifier(&c.constraint_name, &cname)))
            .unwrap_or(false)
            && !dropped_checks.contains(&(module.clone(), table.clone(), cname.clone()));
        if already_there {
            continue;
        }
        let verb = if cur_tables.contains_key(&(module.as_str(), table.as_str())) {
            Verb::Alter
        } else {
            Verb::Create
        };
        let mut local: Vec<DiffOp> = Vec::new();
        push_tx(&mut local, ddl);
        steps.extend(
            OpKey::ForeignKey(module.clone(), format!("{table}#checks")),
            verb,
            verbosename_type(&module, &table),
            local,
        );
    }

    // ── Phase 7: junction tables for new multi-links (and junction-backed
    // single links, which share the exact same junction-table machinery,
    // just capped to one row per source) — folded into the owning type's
    // step, since a user thinks of this as "altering/creating the type to
    // add a multi-link", not as a separate table ────────────────────────────
    for &i in &sort_order {
        let td = &target.types[i];
        if td.abstract_ || td.junction {
            continue;
        }
        let owner_key = OpKey::Table(td.module.clone(), td.table.clone());
        let owner_verb = if new_tables.contains(&(td.module.clone(), td.table.clone())) {
            Verb::Create
        } else {
            Verb::Alter
        };
        let owner_desc = verbosename_type(&td.module, &td.name);
        for ml in &td.multilinks {
            let jt = format!("{}.{}", td.table, ml.name);
            if !cur_tables.contains_key(&(td.module.as_str(), jt.as_str())) {
                let mut local: Vec<DiffOp> = Vec::new();
                emit_junction_table(td, &ml.name, ml.through.as_deref(), target, false, &mut local);
                steps.extend(owner_key.clone(), owner_verb, owner_desc.clone(), local);
                new_tables.insert((td.module.clone(), jt));
            }
        }
        for l in &td.links {
            if !l.is_junction_backed() {
                continue;
            }
            let jt = format!("{}.{}", td.table, l.name);
            if !cur_tables.contains_key(&(td.module.as_str(), jt.as_str())) {
                let mut local: Vec<DiffOp> = Vec::new();
                emit_junction_table(td, &l.name, l.through.as_deref(), target, true, &mut local);
                steps.extend(owner_key.clone(), owner_verb, owner_desc.clone(), local);
                new_tables.insert((td.module.clone(), jt));
            }
        }
    }

    // ── Phase 8: vector columns + indexes (folded into the owning type's step) ──
    for &i in &sort_order {
        let td = &target.types[i];
        if td.abstract_ || td.vector_indexes.is_empty() {
            continue;
        }
        let existing = cur_tables.get(&(td.module.as_str(), td.table.as_str()));
        let table_is_new = new_tables.contains(&(td.module.clone(), td.table.clone()));
        let owner_key = OpKey::Table(td.module.clone(), td.table.clone());
        let owner_verb = if table_is_new { Verb::Create } else { Verb::Alter };
        let owner_desc = verbosename_type(&td.module, &td.name);

        for vi in &td.vector_indexes {
            let col = vi.column_name();
            if existing
                .map(|t| t.columns.iter().any(|c| c.name == col))
                .unwrap_or(false)
            {
                continue;
            }
            let mut local: Vec<DiffOp> = Vec::new();
            push_tx(
                &mut local,
                format!(
                    "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} vector({});",
                    qn(&td.module, &td.table),
                    qi(&col),
                    vi.dimensions
                ),
            );
            let idx_name = vector_index_name(&td.table, vi.index_name.as_deref());
            // Pre-existing tables: CONCURRENTLY (non-transactional step in migration).
            // New tables: plain CREATE INDEX (no rows, no locking concern).
            let use_concurrently = for_migration && !table_is_new;
            let idx_sql = if use_concurrently {
                format!(
                    "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} USING hnsw ({} {});",
                    qi(&idx_name),
                    qn(&td.module, &td.table),
                    qi(&col),
                    vi.ops_class()
                )
            } else {
                format!(
                    "CREATE INDEX IF NOT EXISTS {} ON {} USING hnsw ({} {});",
                    qi(&idx_name),
                    qn(&td.module, &td.table),
                    qi(&col),
                    vi.ops_class()
                )
            };
            local.push(DiffOp {
                sql: idx_sql,
                non_transactional: use_concurrently,
            });
            steps.extend(owner_key.clone(), owner_verb, owner_desc.clone(), local);
        }
    }

    // ── Phase 9: search tsvector columns + GIN indexes (folded likewise) ─────
    for &i in &sort_order {
        let td = &target.types[i];
        if td.abstract_ || td.search_indexes.is_empty() {
            continue;
        }
        let existing = cur_tables.get(&(td.module.as_str(), td.table.as_str()));
        let table_is_new = new_tables.contains(&(td.module.clone(), td.table.clone()));
        let owner_key = OpKey::Table(td.module.clone(), td.table.clone());
        let owner_verb = if table_is_new { Verb::Create } else { Verb::Alter };
        let owner_desc = verbosename_type(&td.module, &td.name);

        for si in &td.search_indexes {
            if si.backend != SearchBackend::Postgres {
                continue;
            }
            let col = si.column_name();
            if existing
                .map(|t| t.columns.iter().any(|c| c.name == col))
                .unwrap_or(false)
            {
                continue;
            }
            let mut local: Vec<DiffOp> = Vec::new();
            let expr = tsvector_expr(si);
            push_tx(
                &mut local,
                format!(
                    "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} tsvector GENERATED ALWAYS AS ({}) STORED;",
                    qn(&td.module, &td.table),
                    qi(&col),
                    expr
                ),
            );
            let idx_name = search_index_name(&td.table, si.index_name.as_deref());
            let use_concurrently = for_migration && !table_is_new;
            let idx_sql = if use_concurrently {
                format!(
                    "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} USING gin ({});",
                    qi(&idx_name),
                    qn(&td.module, &td.table),
                    qi(&col)
                )
            } else {
                format!(
                    "CREATE INDEX IF NOT EXISTS {} ON {} USING gin ({});",
                    qi(&idx_name),
                    qn(&td.module, &td.table),
                    qi(&col)
                )
            };
            local.push(DiffOp {
                sql: idx_sql,
                non_transactional: use_concurrently,
            });
            steps.extend(owner_key.clone(), owner_verb, owner_desc.clone(), local);
        }
    }

    // ── Unique and plain indexes ─────────────────────────────────────────────
    // Only the vector and search passes above used to run here, so every
    // `Exclusive` and `Index` the schema declared existed on a fresh install
    // (`export_schema` emits them) and nowhere else: 283 exclusives in the
    // jaldis schema, none of them enforced in a migrated database.
    let expected_state = schema_to_db_state(target);
    let current_indexes: HashMap<(&str, &str), &[DbIndex]> = current
        .tables
        .iter()
        .map(|t| ((t.schema.as_str(), t.name.as_str()), t.indexes.as_slice()))
        .collect();
    for table in &expected_state.tables {
        let existing = current_indexes
            .get(&(table.schema.as_str(), table.name.as_str()))
            .copied()
            .unwrap_or_default();
        let table_is_new = !current_indexes.contains_key(&(table.schema.as_str(), table.name.as_str()));
        for idx in &table.indexes {
            // Vector and search indexes have neither; their own passes above
            // know the operator class and expression each needs.
            if idx.columns.is_empty() && idx.key.is_none() {
                continue;
            }
            // Postgres auto-names an index created without a name, so the
            // database's name is no guide for a plain column list -- what
            // settles that is the key itself: same columns, same uniqueness,
            // and partial or not. An index over an expression has no column
            // list to compare and is matched by the name this generates.
            let already_there = match &idx.key {
                Some(_) => existing.iter().any(|b| b.name == idx.name),
                None => existing.iter().any(|b| {
                    b.columns == idx.columns
                        && b.is_unique == idx.is_unique
                        && b.predicate.is_some() == idx.predicate.is_some()
                }),
            };
            if already_there {
                continue;
            }
            let use_concurrently = for_migration && !table_is_new;
            let concurrently = if use_concurrently { "CONCURRENTLY " } else { "" };
            let unique = if idx.is_unique { "UNIQUE " } else { "" };
            let body = match &idx.key {
                Some(key) => key.clone(),
                None => format!("({})", idx.columns.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ")),
            };
            let sql = format!(
                "CREATE {unique}INDEX {concurrently}IF NOT EXISTS {} ON {} {}{};",
                qi(&capped_index_name(idx.name.clone())),
                qn(&table.schema, &table.name),
                body,
                idx.predicate.clone().unwrap_or_default(),
            );
            let owner_key = OpKey::Table(table.schema.clone(), table.name.clone());
            let owner_verb = if table_is_new { Verb::Create } else { Verb::Alter };
            let owner_desc = verbosename_type(&table.schema, &table.name);
            steps.extend(
                owner_key,
                owner_verb,
                owner_desc,
                vec![DiffOp {
                    sql,
                    non_transactional: use_concurrently,
                }],
            );
        }
    }

    // ── Phase 10: interface object views (after all tables exist) ────────────
    // In watch mode always re-emit. In migration mode emit the ones that are
    // new, whose definition changed, or that a table phase took down to get
    // at a column underneath them.
    //
    // ── Phase 10.5: interface link views ─────────────────────────────────────
    // Same treatment, one phase later — see `export::generated_views` for why
    // a multi-link needs a view of its own at all (its values live in each
    // implementor's separate junction table, never on the owner row). Must
    // run before Phase 11.5, which queries these views from the
    // cross-implementor exclusivity triggers it emits.
    use crate::export::GeneratedViewKind;
    for kind in [GeneratedViewKind::Object, GeneratedViewKind::Link] {
        for view in target_generated_views.iter().filter(|v| v.kind == kind) {
            let key = (view.module.as_str(), view.name.as_str());
            let exists = cur_views.contains_key(&key);
            let emit = if for_migration {
                torn_down_views.contains(&(view.module.clone(), view.name.clone()))
                    || cur_views.get(&key).map(|&h| h != ddl_hash(&view.ddl)).unwrap_or(true)
            } else {
                true
            };
            if !emit {
                continue;
            }
            // `CREATE VIEW` cannot replace one that is already there, and
            // `CREATE OR REPLACE VIEW` is no help either — it refuses to
            // change a view's column list, which is exactly what an
            // interface gaining or losing a pointer does. So every rebuild
            // drops first, in this same step: the two statements are one
            // decision, and a step the interactive flow rejects must not
            // leave the interface without a relation.
            let mut ddl = Vec::new();
            if exists || !for_migration {
                push_tx(
                    &mut ddl,
                    format!("DROP VIEW IF EXISTS {};", qn(&view.module, &view.name)),
                );
            }
            push_tx(&mut ddl, view.ddl.clone());
            steps.extend(
                OpKey::View(view.module.clone(), view.name.clone()),
                if exists { Verb::Alter } else { Verb::Create },
                verbosename_interface(&view.module, &view.name),
                ddl,
            );
        }
    }

    // ── Phase 11: object-returning functions (after tables and views exist) ──
    let obj_fn_ddls = crate::export::object_function_ddl_with_names(target).map_err(|e| e.to_string())?;
    for (module, name, ddl) in obj_fn_ddls {
        let emit = if for_migration {
            let hash = ddl_hash(&ddl);
            torn_down_functions.contains(&(module.clone(), name.clone()))
                || cur_functions
                    .get(&(module.as_str(), name.as_str()))
                    .map(|&h| h != hash)
                    .unwrap_or(true)
        } else {
            true
        };
        if emit {
            let verb = if cur_functions.contains_key(&(module.as_str(), name.as_str())) {
                Verb::Alter
            } else {
                Verb::Create
            };
            steps.push(
                OpKey::Function(module.clone(), name.clone()),
                verb,
                verbosename_function(&module, &name),
                DiffOp {
                    sql: crate::export::with_body_check_deferred(&ddl),
                    non_transactional: false,
                },
            );
        }
    }

    // Every physical table (including multilink/junction-backed-link tables)
    // `target` still wants — computed here, ahead of Phase 11.5, so that
    // phase can tell a table being *fully dropped* (Phase 12) apart from one
    // that's merely losing a trigger. Reused as-is by Phase 12 itself below.
    let mut target_tables: HashSet<(String, String)> = HashSet::new();
    for td in &target.types {
        if !td.abstract_ {
            target_tables.insert((td.module.clone(), td.table.clone()));
        }
        if !td.abstract_ && !td.junction {
            for ml in &td.multilinks {
                target_tables.insert((td.module.clone(), format!("{}.{}", td.table, ml.name)));
            }
            for l in &td.links {
                if !l.is_junction_backed() {
                    continue;
                }
                target_tables.insert((td.module.clone(), format!("{}.{}", td.table, l.name)));
            }
        }
    }

    // ── Phase 11.5: interface exclusive constraint triggers (folded into the
    // owning concrete table's step — a user thinks of these as part of
    // "altering type X", not as separate objects) ────────────────────────────
    {
        let infos = crate::export::interface_exclusive_trigger_infos(target);

        // What every table's trigger set *should* be once `target` is fully
        // applied — the single source of truth both the add-decisions below
        // and the final drop phase compare `current` against (see
        // `expected_triggers`'s own doc comment for why this must be one
        // shared computation, not two).
        let expected_trigger_map = expected_triggers(target, &type_map);

        // A trigger whose name is expected can still run the wrong function:
        // `SET SCHEMA` moves a table's triggers along with it but leaves
        // their functions behind, still reading the table under its old
        // name. Such a trigger is stale, and is replaced like a missing one.
        let target_trigger_fns = expected_trigger_functions(target, &type_map);
        let expected_fn_of: HashMap<(&str, &str, &str), (&str, &str)> = target_trigger_fns
            .iter()
            .map(|f| {
                (
                    (f.schema.as_str(), f.table.as_str(), f.trigger.as_str()),
                    (f.function_schema.as_str(), f.function.as_str()),
                )
            })
            .collect();
        let current_fn_of: HashMap<(&str, &str, &str), (&str, &str)> = current
            .trigger_functions
            .iter()
            .map(|f| {
                (
                    (f.schema.as_str(), f.table.as_str(), f.trigger.as_str()),
                    (f.function_schema.as_str(), f.function.as_str()),
                )
            })
            .collect();
        let stale: HashSet<(&str, &str, &str)> = current_fn_of
            .iter()
            .filter(|(key, function)| expected_fn_of.get(key).is_some_and(|expected| expected != *function))
            .map(|(key, _)| *key)
            .collect();

        let cur_trigger_map: HashMap<(&str, &str), HashSet<&str>> = current
            .tables
            .iter()
            .map(|t| {
                (
                    (t.schema.as_str(), t.name.as_str()),
                    t.triggers
                        .iter()
                        .map(|n| n.as_str())
                        .filter(|n| !stale.contains(&(t.schema.as_str(), t.name.as_str(), *n)))
                        .collect::<HashSet<_>>(),
                )
            })
            .collect();

        // Every trigger this diff drops: the stale ones above, and the ones
        // the target no longer declares on a table it keeps.
        let mut dropped_triggers: HashSet<(&str, &str, &str)> = stale.clone();
        for cur_table in &current.tables {
            if !target_tables.contains(&(cur_table.schema.clone(), cur_table.name.clone())) {
                continue;
            }
            let expected = expected_trigger_map.get(&(cur_table.schema.clone(), cur_table.name.clone()));
            for trigger in &cur_table.triggers {
                if !expected.is_some_and(|e| e.contains(trigger)) {
                    dropped_triggers.insert((cur_table.schema.as_str(), cur_table.name.as_str(), trigger.as_str()));
                }
            }
        }
        // A function is only dropped once nothing will run it any more: not
        // the target's triggers, and none of the current ones that stay.
        let wanted_fns: HashSet<(&str, &str)> = target_trigger_fns
            .iter()
            .map(|f| (f.function_schema.as_str(), f.function.as_str()))
            .chain(
                current_fn_of
                    .iter()
                    .filter(|(key, _)| !dropped_triggers.contains(*key))
                    .map(|(_, function)| *function),
            )
            .collect();
        let mut dropped_fns: HashSet<(String, String)> = HashSet::new();
        let mut drop_trigger_ops = |schema: &str, table: &str, trigger: &str| -> Vec<DiffOp> {
            let mut ops = vec![DiffOp {
                sql: format!("DROP TRIGGER IF EXISTS {} ON {};", qi(trigger), qn(schema, table)),
                non_transactional: false,
            }];
            // Generated triggers name their function after themselves, which
            // is the only guess left for a baseline that never recorded where
            // the function is.
            let (fn_schema, fn_name) = current_fn_of
                .get(&(schema, table, trigger))
                .copied()
                .unwrap_or((schema, trigger));
            if fn_schema != "_pylon"
                && !wanted_fns.contains(&(fn_schema, fn_name))
                && dropped_fns.insert((fn_schema.to_string(), fn_name.to_string()))
            {
                ops.push(DiffOp {
                    sql: format!("DROP FUNCTION IF EXISTS {}();", qn(fn_schema, fn_name)),
                    non_transactional: false,
                });
            }
            ops
        };

        // A physical table's (module, name) -> the type whose step its
        // trigger changes should fold into. Concrete tables own themselves;
        // junction tables (a multi-link or junction-backed single link's own
        // physical table) fold into the type that declared that link.
        let owner_of = |module: &str, table: &str| -> (OpKey, Verb, String) {
            for &i in &sort_order {
                let td = &target.types[i];
                if td.abstract_ || td.junction {
                    continue;
                }
                let is_owner = td.module == module
                    && (td.table == table
                        || td
                            .multilinks
                            .iter()
                            .any(|ml| format!("{}.{}", td.table, ml.name) == table)
                        || td
                            .links
                            .iter()
                            .any(|l| l.is_junction_backed() && format!("{}.{}", td.table, l.name) == table));
                if is_owner {
                    let verb = if new_tables.contains(&(td.module.clone(), td.table.clone())) {
                        Verb::Create
                    } else {
                        Verb::Alter
                    };
                    return (
                        OpKey::Table(td.module.clone(), td.table.clone()),
                        verb,
                        verbosename_type(&td.module, &td.name),
                    );
                }
            }
            (
                OpKey::Table(module.to_string(), table.to_string()),
                Verb::Alter,
                verbosename_type(module, table),
            )
        };

        // Ahead of the adds below, which re-create these under the same name.
        let mut stale_sorted: Vec<&(&str, &str, &str)> = stale.iter().collect();
        stale_sorted.sort();
        for &(schema, table, trigger) in stale_sorted {
            let (key, verb, desc) = owner_of(schema, table);
            let ops = drop_trigger_ops(schema, table, trigger);
            steps.extend(key, verb, desc, ops);
        }

        struct PendingExclTrigger<'a> {
            info: &'a crate::export::ExclTriggerInfo,
            need_ins: bool,
            need_upd: bool,
            owner: (OpKey, Verb, String),
        }

        let pending: Vec<PendingExclTrigger<'_>> = infos
            .iter()
            .filter_map(|info| {
                let cur = cur_trigger_map
                    .get(&(info.impl_module.as_str(), info.impl_table.as_str()))
                    .cloned()
                    .unwrap_or_default();
                let need_ins = !cur.contains(info.ins_trigger_name.as_str());
                let need_upd = !cur.contains(info.upd_trigger_name.as_str());
                (need_ins || need_upd).then(|| PendingExclTrigger {
                    info,
                    need_ins,
                    need_upd,
                    owner: owner_of(&info.impl_module, &info.impl_table),
                })
            })
            .collect();

        // One guard function is shared by every implementor of the interface,
        // so it is emitted with a single implementor's step — and that has to
        // be whichever of them renders *first*, or the others' triggers name a
        // function that does not exist yet. Steps render in the order their
        // keys were inserted, so an implementor whose table was created
        // earlier in the topological order already sits ahead here; one whose
        // step does not exist yet can only be inserted by this phase, in
        // `pending` order.
        let mut fn_carrier: HashMap<String, usize> = HashMap::new();
        for (index, entry) in pending.iter().enumerate() {
            let position = steps.position(&entry.owner.0).unwrap_or(usize::MAX);
            let beats_carrier = match fn_carrier.get(&entry.info.fn_name) {
                Some(&carrier) => position < steps.position(&pending[carrier].owner.0).unwrap_or(usize::MAX),
                None => true,
            };
            if beats_carrier {
                fn_carrier.insert(entry.info.fn_name.clone(), index);
            }
        }

        for (index, entry) in pending.into_iter().enumerate() {
            let mut local: Vec<DiffOp> = Vec::new();
            if fn_carrier.get(&entry.info.fn_name) == Some(&index) {
                push_tx(&mut local, entry.info.fn_ddl.clone());
            }
            if entry.need_ins {
                push_tx(&mut local, entry.info.ins_ddl.clone());
            }
            if entry.need_upd {
                push_tx(&mut local, entry.info.upd_ddl.clone());
            }
            let (key, verb, desc) = entry.owner;
            steps.extend(key, verb, desc, local);
        }

        // Deletion-policy triggers (single-link Source-side DeleteTarget/
        // DeleteTargetIfOrphan, multilink Source-side same, multilink
        // Target-side DeleteSource) — previously only `export_schema`'s
        // fresh-install path emitted these; the incremental migration path
        // silently never did, so these `on_delete` policies never took
        // effect for anything added via a real migration (confirmed live,
        // `tests/live_execution_on_delete.rs`, before this fix).
        for info in crate::export::deletion_policy_trigger_infos(target, &type_map) {
            let cur = cur_trigger_map
                .get(&(info.table_module.as_str(), info.table_name.as_str()))
                .cloned()
                .unwrap_or_default();
            if !cur.contains(info.trigger_name.as_str()) {
                let (key, verb, desc) = owner_of(&info.table_module, &info.table_name);
                steps.extend(
                    key,
                    verb,
                    desc,
                    vec![DiffOp {
                        sql: info.ddl.clone(),
                        non_transactional: false,
                    }],
                );
            }
        }

        // `@pylon.signal` capture triggers — only for types with a
        // non-empty `signals` list (see `export::signal_trigger_infos`).
        // Adding/removing a signal handler changes the combined `on=`
        // bitmask the walker attaches to the schema, so this naturally
        // adds/drops the trigger on the next migration, same as any other
        // schema change — no separate sync step needed.
        for info in crate::export::signal_trigger_infos(target) {
            let cur = cur_trigger_map
                .get(&(info.table_module.as_str(), info.table_name.as_str()))
                .cloned()
                .unwrap_or_default();
            if !cur.contains(info.trigger_name.as_str()) {
                let (key, verb, desc) = owner_of(&info.table_module, &info.table_name);
                steps.extend(
                    key,
                    verb,
                    desc,
                    vec![DiffOp {
                        sql: info.ddl.clone(),
                        non_transactional: false,
                    }],
                );
            }
        }

        // User-declared schema `Trigger`s — same previously-missing-parity
        // bug as deletion-policy triggers above: only `export_schema`'s
        // fresh-install path used to emit these at all (`emit_triggers` was
        // never called from the incremental migration path), so adding or
        // changing a `Trigger(...)` on an existing type via `migration
        // create` silently did nothing. A changed handler changes this
        // trigger's hash-derived name (`export::trigger_ddl_name`), so an
        // in-place edit surfaces here as "add the new name" — the stale
        // old-named trigger is caught by the generic "drop what's no longer
        // expected" sweep below, using the same `expected_trigger_map`.
        for info in crate::export::user_trigger_infos(target).map_err(|e| e.to_string())? {
            let cur = cur_trigger_map
                .get(&(info.table_module.as_str(), info.table_name.as_str()))
                .cloned()
                .unwrap_or_default();
            if !cur.contains(info.trigger_name.as_str()) {
                let (key, verb, desc) = owner_of(&info.table_module, &info.table_name);
                steps.extend(
                    key,
                    verb,
                    desc,
                    vec![DiffOp {
                        sql: info.ddl.clone(),
                        non_transactional: false,
                    }],
                );
            }
        }

        // Cache-invalidation trigger — every concrete table and every
        // multi-link junction table, unconditionally (not gated by
        // `[cache].enabled`; see the cache layer plan's design decision).
        // Only the per-table attachment is migration content — the trigger
        // *function* itself ships via bootstrap DDL
        // (`stdlib::ddl::CACHE_INVALIDATE_DDL`), applied once by
        // `pylon database initialize`, not per-migration.
        // A HashSet, not a Vec — a junction ("through") type's own `td.table`
        // is the physical join table itself, identical to what the owning
        // type's multilink enumeration below also derives (e.g. `ProductTag`
        // and `Product`'s "tags" multilink both resolve to
        // `"Product.tags"`), so without deduping this would emit the same
        // `CREATE TRIGGER` statement twice for that table.
        let mut cache_trigger_tables: HashSet<(String, String)> = HashSet::new();
        for td in &target.types {
            if td.abstract_ || junction_table_belongs_to_an_interface(target, td) {
                continue;
            }
            cache_trigger_tables.insert((td.module.clone(), td.table.clone()));
            if !td.junction {
                for ml in &td.multilinks {
                    cache_trigger_tables.insert((td.module.clone(), format!("{}.{}", td.table, ml.name)));
                }
                for l in &td.links {
                    if !l.is_junction_backed() {
                        continue;
                    }
                    cache_trigger_tables.insert((td.module.clone(), format!("{}.{}", td.table, l.name)));
                }
            }
        }
        for (module, table) in &cache_trigger_tables {
            let already_present = cur_trigger_map
                .get(&(module.as_str(), table.as_str()))
                .map(|t| t.contains("pylon_cache_invalidate"))
                .unwrap_or(false);
            if !already_present {
                let (key, verb, desc) = owner_of(module, table);
                steps.extend(
                    key,
                    verb,
                    desc,
                    vec![DiffOp {
                        sql: cache_invalidate_trigger_sql(&qn(module, table)),
                        non_transactional: false,
                    }],
                );
            }
        }

        // Drop triggers that no longer exist in the target schema — but not
        // for a table that's being dropped in its entirety (Phase 12): that
        // table's whole existence, triggers included, will be removed via
        // `DROP TABLE ... CASCADE`, so an explicit `DROP TRIGGER` here is
        // both redundant and actively wrong — `owner_of` has no real target
        // type to fold it into for such a table, so it fell back to a bare
        // `Verb::Alter` default, which then won the "first write wins" race
        // for this step's verb/prompt against Phase 12's own correct
        // `Verb::Drop` (confirmed live: `migration create` asked "did you
        // *alter* object type 'Widget'?" for a table being fully dropped).
        for cur_table in &current.tables {
            let key = (cur_table.schema.clone(), cur_table.name.clone());
            if !target_tables.contains(&key) {
                continue;
            }
            let expected = expected_trigger_map.get(&key).cloned().unwrap_or_default();
            for trigger_name in &cur_table.triggers {
                if !expected.contains(trigger_name) {
                    let (owner_key, verb, desc) = owner_of(&cur_table.schema, &cur_table.name);
                    // The function goes with it: a trigger's name follows its
                    // body (see `trigger_names` in `export`), so every codegen
                    // change renames one, and the functions left behind would
                    // accumulate. It is dropped where it really lives, which
                    // for an interface-link trigger is not the table's module.
                    let ops = drop_trigger_ops(&cur_table.schema, &cur_table.name, trigger_name);
                    steps.extend(owner_key, verb, desc, ops);
                }
            }
        }
    }

    // ── Phase 11.9: drop CHECK constraints the schema no longer declares ─────
    // A check's name carries a hash of its own predicate, so editing one adds a
    // second constraint rather than replacing the first, and both then have to
    // hold — a column whose check was corrected would reject every value. Only
    // Pylon's own `…_<hash>_check` names are dropped; a constraint added by
    // hand is left alone.
    let expected_checks: HashSet<(String, String, String)> = crate::export::check_constraints(target)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(module, table, name, _)| (module, table, pg_identifier(&name).to_string()))
        .collect();
    for cur_table in &current.tables {
        if !target_tables.contains(&(cur_table.schema.clone(), cur_table.name.clone())) {
            continue; // Phase 12 drops the whole table.
        }
        for check in &cur_table.checks {
            if !is_generated_check_name(&check.constraint_name) {
                continue;
            }
            let key = (
                cur_table.schema.clone(),
                cur_table.name.clone(),
                check.constraint_name.clone(),
            );
            let stored = (key.0.clone(), key.1.clone(), pg_identifier(&key.2).to_string());
            if expected_checks.contains(&stored) || dropped_checks.contains(&key) {
                continue;
            }
            steps.extend(
                OpKey::ForeignKey(cur_table.schema.clone(), format!("{}#checks", cur_table.name)),
                Verb::Alter,
                verbosename_type(&cur_table.schema, &cur_table.name),
                vec![DiffOp {
                    sql: format!(
                        "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {};",
                        qn(&cur_table.schema, &cur_table.name),
                        qi(&check.constraint_name)
                    ),
                    non_transactional: false,
                }],
            );
        }
    }

    // A link whose target became polymorphic (a concrete type gaining a
    // subtype) loses its foreign key: the subtype's rows live in another table.
    let polymorphic_targets = crate::export::polymorphic_types(target);
    let mut unwanted_fks: HashSet<(String, String, String)> = HashSet::new();
    for t in target.types.iter().filter(|t| !t.abstract_ && !t.junction) {
        for l in &t.links {
            if !polymorphic_targets.contains(&l.target) {
                continue;
            }
            unwanted_fks.insert(if l.is_junction_backed() {
                (
                    t.module.clone(),
                    format!("{}.{}", t.table, l.name),
                    format!("{}_{}_target_fkey", t.table, l.name),
                )
            } else {
                (
                    t.module.clone(),
                    t.table.clone(),
                    format!("{}_{}_fkey", t.table, l.name),
                )
            });
        }
        for ml in t
            .multilinks
            .iter()
            .filter(|ml| polymorphic_targets.contains(&ml.target))
        {
            unwanted_fks.insert((
                t.module.clone(),
                format!("{}.{}", t.table, ml.name),
                format!("{}_{}_target_fkey", t.table, ml.name),
            ));
        }
    }
    for cur_table in &current.tables {
        for fk in &cur_table.foreign_keys {
            let key = (
                cur_table.schema.clone(),
                cur_table.name.clone(),
                fk.constraint_name.clone(),
            );
            // A key into an interface's view was never created to begin with.
            let references_a_table = target
                .types
                .iter()
                .any(|t| !t.abstract_ && t.module == fk.ref_schema && t.table == fk.ref_table);
            if !unwanted_fks.contains(&key) || !references_a_table {
                continue;
            }
            steps.extend(
                OpKey::ForeignKey(cur_table.schema.clone(), cur_table.name.clone()),
                Verb::Alter,
                verbosename_type(&cur_table.schema, &cur_table.name),
                vec![DiffOp {
                    sql: format!(
                        "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {};",
                        qn(&cur_table.schema, &cur_table.name),
                        qi(&fk.constraint_name)
                    ),
                    non_transactional: false,
                }],
            );
        }
    }

    // ── Phase 11.95: drop functions that moved to another module ─────────────
    // `CREATE OR REPLACE` in the new module leaves the old definition where
    // it was, still reading the tables under their old names. Only a
    // function the schema now declares elsewhere: a live database also lists
    // trigger and bootstrap functions, which this has no business touching.
    {
        let target_fns: HashSet<(&str, &str)> = target
            .functions
            .iter()
            .map(|f| (f.module.as_str(), f.name.as_str()))
            .collect();
        let target_fn_names: HashSet<&str> = target.functions.iter().map(|f| f.name.as_str()).collect();
        let mut moved: Vec<(&str, &str)> = current
            .functions
            .iter()
            .map(|f| (f.schema.as_str(), f.name.as_str()))
            .filter(|key| !target_fns.contains(key) && target_fn_names.contains(key.1))
            .collect();
        moved.sort();
        moved.dedup();
        for (module, name) in moved {
            let pg_name = if module == "default" { "public" } else { module };
            steps.push(
                OpKey::Function(module.to_string(), name.to_string()),
                Verb::Drop,
                verbosename_function(module, name),
                DiffOp {
                    sql: format!(
                        "DO $$ DECLARE r record; BEGIN \
                         FOR r IN SELECT p.oid::regprocedure AS sig FROM pg_proc p \
                         JOIN pg_namespace n ON n.oid = p.pronamespace \
                         WHERE n.nspname = '{}' AND p.proname = '{}' \
                         LOOP EXECUTE 'DROP FUNCTION ' || r.sig; END LOOP; END $$;",
                        pg_name.replace('\'', "''"),
                        name.replace('\'', "''")
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 11.96: drop generated trigger functions nothing runs ───────────
    // Left behind by drops that looked for them in the wrong schema, before
    // trigger functions were tracked where they live. Only names Pylon
    // generates, so a hand-written function is never touched.
    {
        let target_trigger_fns = expected_trigger_functions(target, &type_map);
        let wanted: HashSet<(&str, &str)> = target_trigger_fns
            .iter()
            .map(|f| (f.function_schema.as_str(), f.function.as_str()))
            .collect();
        let mut orphans: Vec<&DbFunctionName> = current
            .orphaned_trigger_functions
            .iter()
            .filter(|f| is_generated_trigger_function_name(&f.name))
            .filter(|f| !wanted.contains(&(f.schema.as_str(), f.name.as_str())))
            .collect();
        orphans.sort();
        for f in orphans {
            steps.push(
                OpKey::Function(f.schema.clone(), f.name.clone()),
                Verb::Drop,
                verbosename_function(&f.schema, &f.name),
                DiffOp {
                    sql: format!("DROP FUNCTION IF EXISTS {}();", qn(&f.schema, &f.name)),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 12: drop removed tables ────────────────────────────────────────
    for cur_table in &current.tables {
        let key = (cur_table.schema.clone(), cur_table.name.clone());
        if !target_tables.contains(&key) {
            steps.push(
                OpKey::Table(cur_table.schema.clone(), cur_table.name.clone()),
                Verb::Drop,
                verbosename_type(&cur_table.schema, &cur_table.name),
                DiffOp {
                    sql: format!(
                        "DROP TABLE IF EXISTS {} CASCADE;",
                        qn(&cur_table.schema, &cur_table.name)
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 13: drop removed enums ─────────────────────────────────────────
    let target_enum_set: HashSet<(String, String)> = target
        .enums
        .iter()
        .map(|e| (e.module.clone(), e.name.clone()))
        .collect();
    for cur_enum in &current.enums {
        if !target_enum_set.contains(&(cur_enum.schema.clone(), cur_enum.name.clone())) {
            steps.push(
                OpKey::Scalar(cur_enum.schema.clone(), cur_enum.name.clone()),
                Verb::Drop,
                verbosename_scalar(&cur_enum.schema, &cur_enum.name),
                DiffOp {
                    sql: format!(
                        "DROP TYPE IF EXISTS {}.{} CASCADE;",
                        pg_schema(&cur_enum.schema),
                        qi(&cur_enum.name)
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 13.5: drop removed composite types ─────────────────────────────
    // After the tables, so a dropped column takes its dependency with it. No
    // CASCADE: a composite type still held by a column is a diff that got
    // something wrong, and failing says so rather than taking the column
    // along with it.
    let target_composite_set: HashSet<(String, String)> = target_tuples
        .iter()
        .map(|t| (t.module.clone(), t.name.clone()))
        .collect();
    for cur_composite in &current.composites {
        if !target_composite_set.contains(&(cur_composite.schema.clone(), cur_composite.name.clone())) {
            steps.push(
                OpKey::TupleType(cur_composite.schema.clone(), cur_composite.name.clone()),
                Verb::Drop,
                format!("tuple type '{}::{}'", cur_composite.schema, cur_composite.name),
                DiffOp {
                    sql: format!(
                        "DROP TYPE IF EXISTS {}.{};",
                        pg_schema(&cur_composite.schema),
                        qi(&cur_composite.name)
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 14: drop removed domains ───────────────────────────────────────
    let target_domain_set: HashSet<(String, String)> = target
        .scalars
        .iter()
        .map(|s| (s.module.clone(), s.name.clone()))
        .collect();
    for cur_domain in &current.domains {
        if !target_domain_set.contains(&(cur_domain.schema.clone(), cur_domain.name.clone())) {
            steps.push(
                OpKey::Scalar(cur_domain.schema.clone(), cur_domain.name.clone()),
                Verb::Drop,
                verbosename_scalar(&cur_domain.schema, &cur_domain.name),
                DiffOp {
                    sql: format!(
                        "DROP DOMAIN IF EXISTS {}.{} CASCADE;",
                        pg_schema(&cur_domain.schema),
                        qi(&cur_domain.name)
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 14.5: drop removed sequences (folded into their scalar's drop
    // step by name, matching phase 2.5's own OpKey::Scalar grouping) ────────
    let target_sequence_set: HashSet<(String, String)> = target
        .scalars
        .iter()
        .filter(|s| s.is_sequence)
        .map(|s| (s.module.clone(), format!("{}_seq", s.name)))
        .collect();
    for cur_seq in &current.sequences {
        if !target_sequence_set.contains(&(cur_seq.schema.clone(), cur_seq.name.clone())) {
            let scalar_name = cur_seq.name.strip_suffix("_seq").unwrap_or(&cur_seq.name).to_string();
            steps.push(
                OpKey::Scalar(cur_seq.schema.clone(), scalar_name.clone()),
                Verb::Drop,
                verbosename_scalar(&cur_seq.schema, &scalar_name),
                DiffOp {
                    sql: format!(
                        "DROP SEQUENCE IF EXISTS {}.{};",
                        pg_schema(&cur_seq.schema),
                        qi(&cur_seq.name)
                    ),
                    non_transactional: false,
                },
            );
        }
    }

    // ── Phase 15: drop removed modules ───────────────────────────────────────
    for module in &current.schemas {
        if module == "default" {
            continue;
        } // never drop public
        if !target_schemas.contains(module) {
            steps.push(
                OpKey::Module(module.clone()),
                Verb::Drop,
                verbosename_module(module),
                DiffOp {
                    sql: format!("DROP SCHEMA IF EXISTS {} CASCADE;", pg_schema(module)),
                    non_transactional: false,
                },
            );
        }
    }

    Ok(steps.finish())
}

fn push_tx(ops: &mut Vec<DiffOp>, sql: String) {
    ops.push(DiffOp {
        sql,
        non_transactional: false,
    });
}

/// `DROP VIEW` for every generated interface view that already exists over
/// `(module, table)`, recording each in `torn_down` so Phases 10/10.5 know
/// to rebuild it.
///
/// Postgres refuses to drop or retype a column a view selects — "cannot
/// drop column required_components of table ... because other objects
/// depend on it" — and an interface view selects its pointers straight out
/// of every implementor's table, so that work cannot start until the view
/// is gone. Caller-side gating on *which* changes a view blocks (see
/// `emit_column_diff`'s return value) keeps a migration that only adds
/// columns or moves defaults around from disturbing any view.
///
/// `IF EXISTS` and the repetition across implementors are both deliberate:
/// one view spans several tables, each of which gets its own step, and a
/// step may be rejected on its own in the interactive flow — so every step
/// that needs the view gone says so, and the ones that find it already
/// gone are no-ops.
fn view_teardown(
    target_views: &[crate::export::GeneratedView],
    existing_views: &HashMap<(&str, &str), &str>,
    module: &str,
    table: &str,
    torn_down: &mut HashSet<(String, String)>,
) -> Vec<DiffOp> {
    let mut ops = Vec::new();
    for view in target_views {
        if !view.reads.iter().any(|(m, r)| m == module && r == table) {
            continue;
        }
        if !existing_views.contains_key(&(view.module.as_str(), view.name.as_str())) {
            continue;
        }
        torn_down.insert((view.module.clone(), view.name.clone()));
        push_tx(
            &mut ops,
            format!("DROP VIEW IF EXISTS {};", qn(&view.module, &view.name)),
        );
    }
    ops
}

// ── Default resolution ────────────────────────────────────────────────────────

/// Return the effective SQL DEFAULT for a property, compiling `default_pyql`
/// with the schema IR compiler if needed. `None` when a column DEFAULT cannot
/// hold it — `compile_insert` expands that one into the insert instead.
fn resolve_default(p: &crate::schema::PropertyDescriptor, schema: &SchemaDescriptor) -> Option<String> {
    if let Some(sql) = &p.default_sql {
        return Some(sql.clone());
    }
    if let Some(pyql) = &p.default_pyql {
        return crate::ir::column_default_sql(pyql, schema);
    }
    None
}

/// Test-only accessor so `export` can assert its DDL matches what a
/// migration would produce for the same property.
#[cfg(test)]
pub(crate) fn resolve_default_for_test(
    p: &crate::schema::PropertyDescriptor,
    schema: &SchemaDescriptor,
) -> Option<String> {
    resolve_default(p, schema)
}

fn resolve_link_default(l: &crate::schema::LinkDescriptor, schema: &SchemaDescriptor) -> Option<String> {
    if let Some(pyql) = &l.default_pyql {
        return crate::ir::column_default_sql(pyql, schema);
    }
    None
}

// ── CREATE TABLE for a new type ───────────────────────────────────────────────

fn emit_create_table(td: &TypeDescriptor, schema: &SchemaDescriptor, ops: &mut Vec<DiffOp>) {
    let mut lines: Vec<String> = Vec::new();
    for p in &td.properties {
        let not_null = if p.nullable { "" } else { " NOT NULL" };
        let default = resolve_default(p, schema)
            .map(|d| format!(" DEFAULT {}", d))
            .unwrap_or_default();
        lines.push(format!(
            "    {} {}{}{}",
            qi(&p.name),
            col_type_str(p, &td.module),
            not_null,
            default
        ));
    }
    for l in &td.links {
        if l.is_junction_backed() {
            continue;
        }
        let not_null = if l.nullable { "" } else { " NOT NULL" };
        let default = resolve_link_default(l, schema)
            .map(|d| format!(" DEFAULT {}", d))
            .unwrap_or_default();
        lines.push(format!(
            "    {} uuid{}{}",
            qi(&format!("{}_id", l.name)),
            not_null,
            default
        ));
    }
    let pk_cols: Vec<String> = td.properties.iter().filter(|p| p.is_pk).map(|p| qi(&p.name)).collect();
    if !pk_cols.is_empty() {
        lines.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
    }
    push_tx(
        ops,
        format!(
            "CREATE TABLE IF NOT EXISTS {} (\n{}\n);",
            qn(&td.module, &td.table),
            lines.join(",\n")
        ),
    );
}

/// `CREATE OR REPLACE TRIGGER` statement wiring `qualified_table` into the
/// cache-invalidation notify function (see `stdlib::ddl::CACHE_INVALIDATE_DDL`).
/// Statement-level, not row-level — tier 1 invalidation only needs one notify
/// per write statement.
fn cache_invalidate_trigger_sql(qualified_table: &str) -> String {
    format!(
        "CREATE OR REPLACE TRIGGER pylon_cache_invalidate\n    AFTER INSERT OR UPDATE OR DELETE ON {}\n    FOR EACH STATEMENT EXECUTE FUNCTION _pylon.notify_cache_invalidate();",
        qualified_table
    )
}

// ── Column diff for an existing table ─────────────────────────────────────────

/// `for_migration`: true = migration-file mode, false = watch mode.
/// `fill_cols`: column names that will be backfilled via a fill expression.
///   For migration mode, new NOT NULL columns in this set are added as nullable
///   first (the fill + SET NOT NULL comes later); in watch mode fills are unused.
/// Returns true when it emitted a column drop or a retype — the only two
/// column changes a dependent view stands in the way of, so the caller
/// takes the interface views over this table down ahead of `ops` (see
/// `view_teardown`) and leaves the rest alone.
#[must_use]
#[allow(clippy::too_many_arguments)]
fn emit_column_diff(
    td: &TypeDescriptor,
    existing: &DbTable,
    ops: &mut Vec<DiffOp>,
    for_migration: bool,
    fill_cols: &HashSet<String>,
    schema: &SchemaDescriptor,
    required_input: &mut Vec<RequiredInput>,
    dropped_checks: &mut HashSet<(String, String, String)>,
) -> bool {
    let existing_col_map: HashMap<&str, &DbColumn> = existing.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut blocks_dependent_views = false;

    // ── Add new columns ───────────────────────────────────────────────────────
    for p in &td.properties {
        if existing_col_map.contains_key(p.name.as_str()) {
            continue;
        }
        let eff_default = resolve_default(p, schema);
        let needs_fill = for_migration && !p.nullable && eff_default.is_none() && fill_cols.contains(&p.name);
        let not_null = if p.nullable || needs_fill { "" } else { " NOT NULL" };
        let default = eff_default.map(|d| format!(" DEFAULT {}", d)).unwrap_or_default();
        push_tx(
            ops,
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {}{}{};",
                qn(&td.module, &td.table),
                qi(&p.name),
                col_type_str(p, &td.module),
                not_null,
                default
            ),
        );
    }
    for l in &td.links {
        if l.is_junction_backed() {
            continue;
        }
        let col = format!("{}_id", l.name);
        if existing_col_map.contains_key(col.as_str()) {
            continue;
        }
        let eff_default = resolve_link_default(l, schema);
        let needs_fill = for_migration && !l.nullable && eff_default.is_none() && fill_cols.contains(&col);
        let not_null = if l.nullable || needs_fill { "" } else { " NOT NULL" };
        let default = eff_default.map(|d| format!(" DEFAULT {}", d)).unwrap_or_default();
        push_tx(
            ops,
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} uuid{}{};",
                qn(&td.module, &td.table),
                qi(&col),
                not_null,
                default
            ),
        );
    }

    // ── Type changes on existing columns ──────────────────────────────────────
    // e.g. a property gaining a registered custom scalar's own DOMAIN (see
    // PropertyDescriptor.column_type), or any other base-type change.
    // `(column, target type, has a default to drop first, is a tuple)` — the
    // last because a tuple's column needs a conversion no cast can express,
    // and only the property itself knows it is one.
    let type_changes: Vec<(&str, String, bool, bool)> = td
        .properties
        .iter()
        .filter_map(|p| {
            let cur = existing_col_map.get(p.name.as_str())?;
            if cur.is_generated {
                return None;
            }
            let target_type = col_type_str(p, &td.module);
            pg_type_changed(&target_type, &cur.pg_type).then_some((
                p.name.as_str(),
                target_type,
                cur.column_default.is_some(),
                crate::schema::tuple_type::property_column_type(p, &td.module).is_some(),
            ))
        })
        .collect();
    if !type_changes.is_empty() {
        // Postgres refuses ALTER COLUMN TYPE while a view selects the
        // column; the caller takes those views down ahead of everything
        // here and has Phase 10 rebuild them.
        blocks_dependent_views = true;
        drop_generated_checks(&td.module, &td.table, existing, ops, dropped_checks);
        for (col, target_type, has_default, to_tuple) in &type_changes {
            // Postgres checks the *existing* DEFAULT against the new type
            // before any `SET DEFAULT` further down can replace it, and
            // refuses ("default for column ... cannot be cast automatically").
            // Dropping it first leaves the column bare for exactly as long as
            // the type change takes; the new default is set below.
            if *has_default {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                        qn(&td.module, &td.table),
                        qi(col)
                    ),
                );
            }
            // The conversion expression is a placeholder, not a blind cast —
            // an interactive caller offers `default_expr` (identical to what
            // this used to emit unconditionally) and lets the user override
            // it with their own PyQL expression before substituting it in;
            // `diff_schema_ops`/`watch` callers that never resolve any
            // `required_input` still get the exact same default behavior via
            // `RequiredInput::default_expr`-as-fallback at the CLI layer.
            let placeholder = format!("cast_expr__{col}");
            // PostgreSQL has no enum-to-enum cast, so a column moving between
            // two enums (a renamed one, most often) has to go through `text`.
            // Only for an enum target: a numeric conversion routed through
            // text would change what it accepts.
            let default_expr = if *to_tuple {
                tuple_conversion_expr(col, target_type)
            } else if enum_target(schema, target_type) {
                let text_type = if target_type.ends_with("[]") { "text[]" } else { "text" };
                format!("{}::{text_type}::{target_type}", qi(col))
            } else {
                format!("{}::{target_type}", qi(col))
            };
            required_input.push(RequiredInput {
                placeholder: placeholder.clone(),
                prompt: format!(
                    "Please specify a conversion expression to alter the type of property '{col}' of {}",
                    verbosename_type(&td.module, &td.name),
                ),
                default_expr,
                type_name: format!("{}::{}", td.module, td.name),
            });
            push_tx(
                ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} TYPE {} USING \\({});",
                    qn(&td.module, &td.table),
                    qi(col),
                    target_type,
                    placeholder
                ),
            );
        }
    }

    // ── Nullability + DEFAULT changes on existing columns ─────────────────────
    for p in &td.properties {
        let Some(cur) = existing_col_map.get(p.name.as_str()) else {
            continue;
        };
        if cur.is_generated {
            continue;
        }
        if !cur.nullable && p.nullable {
            // NOT NULL → nullable: always safe, no fill needed.
            push_tx(
                ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL;",
                    qn(&td.module, &td.table),
                    qi(&p.name)
                ),
            );
        } else if cur.nullable && !p.nullable && !for_migration {
            // nullable → NOT NULL: safe in watch mode (dev DB, typically no rows).
            push_tx(
                ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                    qn(&td.module, &td.table),
                    qi(&p.name)
                ),
            );
            // In migration mode this is intentionally skipped; the fill mechanism
            // emits UPDATE + SET NOT NULL after the main diff body.
        }

        // DEFAULT changes
        let target_default = resolve_default(p, schema);
        let db_default = cur.column_default.as_deref();
        match (&target_default, db_default) {
            (Some(want), Some(have)) if want != have => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                        qn(&td.module, &td.table),
                        qi(&p.name),
                        want
                    ),
                );
            }
            (Some(want), None) => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                        qn(&td.module, &td.table),
                        qi(&p.name),
                        want
                    ),
                );
            }
            (None, Some(_)) => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                        qn(&td.module, &td.table),
                        qi(&p.name)
                    ),
                );
            }
            _ => {}
        }
    }
    for l in &td.links {
        if l.is_junction_backed() {
            continue;
        }
        let col = format!("{}_id", l.name);
        let Some(cur) = existing_col_map.get(col.as_str()) else {
            continue;
        };
        if !cur.nullable && l.nullable {
            push_tx(
                ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL;",
                    qn(&td.module, &td.table),
                    qi(&col)
                ),
            );
        } else if cur.nullable && !l.nullable && !for_migration {
            push_tx(
                ops,
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                    qn(&td.module, &td.table),
                    qi(&col)
                ),
            );
        }

        let target_default = resolve_link_default(l, schema);
        let db_default = cur.column_default.as_deref();
        match (&target_default, db_default) {
            (Some(want), Some(have)) if want != have => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                        qn(&td.module, &td.table),
                        qi(&col),
                        want
                    ),
                );
            }
            (Some(want), None) => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                        qn(&td.module, &td.table),
                        qi(&col),
                        want
                    ),
                );
            }
            (None, Some(_)) => {
                push_tx(
                    ops,
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                        qn(&td.module, &td.table),
                        qi(&col)
                    ),
                );
            }
            _ => {}
        }
    }

    // ── Drop removed columns ──────────────────────────────────────────────────
    let target_cols: HashSet<String> = td
        .properties
        .iter()
        .map(|p| p.name.clone())
        .chain(
            td.links
                .iter()
                .filter(|l| !l.is_junction_backed())
                .map(|l| format!("{}_id", l.name)),
        )
        .collect();
    for col in &existing.columns {
        let n = col.name.as_str();
        if target_cols.contains(n) {
            continue;
        }
        if n.starts_with("__") && n.ends_with("__") {
            continue;
        }
        // Same reason as a retype: a view selecting this column blocks the
        // drop outright ("because other objects depend on it").
        blocks_dependent_views = true;
        push_tx(
            ops,
            format!(
                "ALTER TABLE {} DROP COLUMN IF EXISTS {};",
                qn(&td.module, &td.table),
                qi(n)
            ),
        );
    }

    blocks_dependent_views
}

// ── FK diff for an existing table ─────────────────────────────────────────────

fn emit_fk_diff(
    td: &TypeDescriptor,
    existing: Option<&DbTable>,
    type_map: &HashMap<String, (&str, &str)>,
    polymorphic: &HashSet<String>,
    ops: &mut Vec<DiffOp>,
) {
    use crate::schema::{DeleteAction, DeleteSide};

    let existing_fk_names: HashSet<&str> = existing
        .map(|e| e.foreign_keys.iter().map(|fk| fk.constraint_name.as_str()).collect())
        .unwrap_or_default();

    for l in &td.links {
        if l.is_junction_backed() {
            continue;
        }
        // Enforced by `export::interface_link_trigger_infos` instead: the
        // target is a view, and PostgreSQL will not reference one.
        if polymorphic.contains(&l.target) {
            continue;
        }
        let cname = format!("{}_{}_fkey", td.table, l.name);
        if existing_fk_names.contains(cname.as_str()) {
            continue;
        }
        let Some((tgt_module, tgt_table)) = type_map.get(&l.target) else {
            continue;
        };
        // See `export::needs_deferred_target_fk`'s doc comment — a
        // Source-side DeleteTarget/DeleteTargetIfOrphan trigger deletes the
        // target while the still-not-yet-removed owner row would otherwise
        // trip an immediate RESTRICT on this very FK (confirmed live via
        // `tests/live_execution_on_delete.rs`); force it deferrable so the
        // check only runs at commit, after both deletes have completed.
        let needs_deferred = crate::export::needs_deferred_target_fk(&l.on_delete);
        let on_delete = l
            .on_delete
            .iter()
            .find(|p| p.side == DeleteSide::Target)
            .map(|p| match &p.action {
                DeleteAction::Restrict if needs_deferred => " DEFERRABLE INITIALLY DEFERRED",
                DeleteAction::Restrict => " ON DELETE RESTRICT",
                DeleteAction::DeferredRestrict => " DEFERRABLE INITIALLY DEFERRED",
                DeleteAction::DeleteSource => " ON DELETE CASCADE",
                DeleteAction::Allow => " ON DELETE SET NULL",
                _ => " ON DELETE RESTRICT",
            })
            .unwrap_or(if needs_deferred {
                " DEFERRABLE INITIALLY DEFERRED"
            } else {
                " ON DELETE RESTRICT"
            });
        push_tx(
            ops,
            format!(
                "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {}(id){};",
                qn(&td.module, &td.table),
                qi(&cname),
                qi(&format!("{}_id", l.name)),
                qn(tgt_module, tgt_table),
                on_delete
            ),
        );
    }
}

// ── Junction table for a new multi-link ───────────────────────────────────────

// Every parameter here is one independent axis of a junction table's shape
// (name, target, through-type, delete policy, cardinality), and they come
// from three different places in the caller. Bundling them into a
// params struct would move the same ten fields one level out without making
// any call site clearer.
#[allow(clippy::too_many_arguments)]
fn emit_junction_table(
    td: &TypeDescriptor,
    ml_name: &str,
    through: Option<&str>,
    schema: &SchemaDescriptor,
    single: bool,
    ops: &mut Vec<DiffOp>,
) {
    let jt_name = format!("{}.{}", td.table, ml_name);
    let src_on_delete = " ON DELETE CASCADE";
    // The target FK is added by the FK pass below, not inline — the target's
    // own table may not exist yet. See `export::junction_fk_constraints`.
    let mut col_lines = format!(
        "    source uuid NOT NULL REFERENCES {}(id){},\n    target uuid NOT NULL",
        qn(&td.module, &td.table),
        src_on_delete,
    );

    // Extra columns from the through junction type.
    if let Some(through_qname) = through
        && let Some(through_td) = schema
            .types
            .iter()
            .find(|t| format!("{}::{}", t.module, t.name) == through_qname && t.junction)
    {
        for p in &through_td.properties {
            if p.name == "id" {
                continue;
            }
            let not_null = if p.nullable { "" } else { " NOT NULL" };
            col_lines.push_str(&format!(
                ",\n    {} {}{}",
                qi(&p.name),
                col_type_str(p, &through_td.module),
                not_null
            ));
        }
    }

    let pk_clause = if single {
        "PRIMARY KEY (source)"
    } else {
        "PRIMARY KEY (source, target)"
    };
    // An exclusive junction's `UNIQUE (target)` is left to the index pass,
    // which also adds it to a junction that already exists.
    push_tx(
        ops,
        format!(
            "CREATE TABLE IF NOT EXISTS {} (\n{},\n    {}\n);",
            qn(&td.module, &jt_name),
            col_lines,
            pk_clause,
        ),
    );
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{EnumDescriptor, LinkDescriptor, PropertyDescriptor, SchemaDescriptor, TypeDescriptor};

    fn empty_state() -> DbState {
        DbState::default()
    }

    fn prop(name: &str, pg_type: &str, nullable: bool) -> PropertyDescriptor {
        PropertyDescriptor {
            name: name.into(),
            pg_type: pg_type.into(),
            nullable,
            default_sql: if name == "id" { Some("uuidv7()".into()) } else { None },
            default_pyql: None,
            description: None,
            check_constraints: vec![],
            is_exclusive: name == "id",
            is_pk: name == "id",
            is_readonly: name == "id",
            rewrites: vec![],
            tuple_members: None,
            column_type: None,
        }
    }

    fn simple_type(module: &str, name: &str, table: &str) -> TypeDescriptor {
        TypeDescriptor {
            name: name.into(),
            module: module.into(),
            table: table.into(),
            abstract_: false,
            materialized: false,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![prop("id", "uuid", false), prop("name", "text", true)],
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

    // ── schema_content_changed ──────────────────────────────────────────────

    #[test]
    fn test_schema_content_changed_detects_a_readonly_only_flip() {
        // The exact previously-broken case: `is_readonly` has zero DDL
        // footprint, so `diff_schema_steps`/`diff_schema_ops` alone would
        // never notice this change at all.
        let before = simple_type("default", "Person", "Person");
        let mut after = before.clone();
        after.properties[1].is_readonly = true; // "name"
        assert_ne!(before.properties[1].is_readonly, after.properties[1].is_readonly);

        let schema_before = SchemaDescriptor {
            types: vec![before],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let schema_after = SchemaDescriptor {
            types: vec![after],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert!(schema_content_changed(&schema_after, Some(&schema_before)));
    }

    #[test]
    fn test_schema_content_changed_detects_a_new_rewrite() {
        let before = simple_type("default", "Person", "Person");
        let mut after = before.clone();
        after.properties[1].rewrites.push(crate::schema::RewriteEntry {
            on: 1,
            handler: "str_upper(.name)".into(),
        });

        let schema_before = SchemaDescriptor {
            types: vec![before],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let schema_after = SchemaDescriptor {
            types: vec![after],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert!(schema_content_changed(&schema_after, Some(&schema_before)));
    }

    #[test]
    fn test_schema_content_changed_is_false_for_identical_schemas() {
        let t = simple_type("default", "Person", "Person");
        let schema = SchemaDescriptor {
            types: vec![t],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let other = schema.clone();
        assert!(!schema_content_changed(&schema, Some(&other)));
    }

    #[test]
    fn test_schema_content_changed_true_against_none_when_target_is_non_empty() {
        let t = simple_type("default", "Person", "Person");
        let schema = SchemaDescriptor {
            types: vec![t],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert!(
            schema_content_changed(&schema, None),
            "no prior snapshot at all must count as changed"
        );
    }

    #[test]
    fn test_schema_content_changed_false_against_none_when_target_is_also_empty() {
        let schema = SchemaDescriptor::default();
        assert!(!schema_content_changed(&schema, None));
    }

    #[test]
    fn test_schema_content_changed_still_true_when_ddl_visible_things_also_changed() {
        // A DDL-visible change (a whole new type) must also register —
        // this function is meant to be OR'd with diff_schema_steps's own
        // result, not treated as mutually exclusive with it.
        let schema_before = SchemaDescriptor::default();
        let schema_after = SchemaDescriptor {
            types: vec![simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert!(schema_content_changed(&schema_after, Some(&schema_before)));
    }

    #[test]
    fn test_schema_content_changed_detects_a_new_channel() {
        // A `Channel` has zero physical DDL footprint — nothing about it
        // ever shows up in `diff_schema_steps`/`diff_schema_ops`, so its
        // mere addition is exactly the class of change this function
        // exists to catch, same as the readonly/rewrite cases above.
        let schema_before = SchemaDescriptor::default();
        let schema_after = SchemaDescriptor {
            channels: vec![crate::schema::ChannelDescriptor {
                name: "UserUpdates".into(),
                module: "default".into(),
                wire_name: "default__user_updates".into(),
                payload: crate::schema::ChannelPayload::Scalar("text".into()),
                description: None,
            }],
            ..Default::default()
        };
        assert!(schema_content_changed(&schema_after, Some(&schema_before)));
    }

    #[test]
    fn test_new_schema_and_table() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("catalog", "Product", "Product")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("CREATE SCHEMA IF NOT EXISTS \"catalog\""),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("CREATE TABLE IF NOT EXISTS \"catalog\".\"Product\""),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("CREATE OR REPLACE TRIGGER pylon_cache_invalidate\n    AFTER INSERT OR UPDATE OR DELETE ON \"catalog\".\"Product\""),
            "new table must get the cache-invalidation trigger; got:\n{joined}"
        );
    }

    fn widget_with_trigger(on: u8, timing: &str, handler: &str) -> TypeDescriptor {
        let mut t = simple_type("default", "Widget", "Widget");
        t.triggers = vec![crate::schema::TriggerDescriptor {
            on,
            timing: timing.into(),
            handler: handler.into(),
        }];
        t
    }

    #[test]
    fn test_new_table_with_user_trigger_emits_the_compiled_trigger_ddl() {
        // Regression guard for the previously-missing incremental-migration
        // path: `export_schema` always emitted a schema's user-declared
        // `Trigger`s, but `diff_schema`/`diff_schema_steps` (the path
        // `migration create` actually uses) never did, so adding a
        // `Trigger(...)` to an existing type had zero effect on a real
        // migration.
        let schema = SchemaDescriptor {
            types: vec![widget_with_trigger(
                1,
                "After",
                "update Widget set { name := __new__.name }",
            )],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(joined.contains("NEW.\"name\""), "got:\n{joined}");
    }

    #[test]
    fn a_trigger_emitted_by_an_older_build_is_replaced() {
        // The delivery half of content-addressed trigger names: because a
        // trigger's name now hashes its body, a database whose trigger was
        // written by an older emitter carries a *different* name than the
        // current one, and that difference is what the diff can see. Before
        // this, the name was derived from the table and pointer alone, so a
        // fix to trigger codegen produced no diff at all and the old body
        // stayed until the table was dropped.
        //
        // Simulated by renaming the trigger in the baseline, which is
        // exactly what an emitter change looks like from the diff's side.
        let schema = SchemaDescriptor {
            types: vec![widget_with_trigger(
                1,
                "After",
                "update Widget set { name := __new__.name }",
            )],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let mut stale = schema_to_db_state(&schema);
        let current_name = stale
            .tables
            .iter()
            .flat_map(|t| t.triggers.iter().cloned())
            .find(|n| n.starts_with("Widget_"))
            .expect("the fixture should project a Widget trigger");
        let stale_name = "Widget_trg_0badc0de".to_string();
        for table in &mut stale.tables {
            for trigger in &mut table.triggers {
                if *trigger == current_name {
                    *trigger = stale_name.clone();
                }
            }
        }

        let joined = diff_schema(&schema, &stale).unwrap().join("\n");
        assert!(
            joined.contains(&format!("DROP TRIGGER IF EXISTS \"{stale_name}\"")),
            "the stale trigger should be dropped, got:\n{joined}"
        );
        assert!(
            joined.contains(&current_name),
            "the current trigger should be created, got:\n{joined}"
        );
        // The stale trigger's function goes with it — a rename would
        // otherwise leave a dead function behind on every codegen change.
        assert!(
            joined.contains(&format!("DROP FUNCTION IF EXISTS \"public\".\"{stale_name}\"()")),
            "the orphaned function should be dropped, got:\n{joined}"
        );
    }

    #[test]
    fn test_user_trigger_already_present_in_offline_baseline_produces_no_further_steps() {
        // Same "phantom step" bug class fixed earlier for cache-invalidate/
        // signal triggers: `schema_to_db_state`'s projection must recognize
        // a user Trigger as already present, or `migration create` would
        // propose recreating it forever, even with zero real schema changes.
        let schema = SchemaDescriptor {
            types: vec![widget_with_trigger(
                1,
                "After",
                "update Widget set { name := __new__.name }",
            )],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let baseline = schema_to_db_state(&schema);
        let steps = diff_schema_steps(&schema, &baseline, &HashMap::new()).unwrap();
        assert!(
            steps.is_empty(),
            "expected zero further migration steps, got: {steps:?}"
        );
    }

    #[test]
    fn a_link_target_gaining_a_subtype_loses_its_foreign_key() {
        let mut order = simple_type("default", "Order", "Order");
        order.links.push(LinkDescriptor {
            name: "customer".into(),
            target: "default::Person".into(),
            nullable: false,
            through: None,
            description: None,
            default_pyql: None,
            is_exclusive: false,
            is_readonly: false,
            rewrites: vec![],
            on_delete: vec![],
        });
        let before = SchemaDescriptor {
            types: vec![order, simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let mut after = before.clone();
        let mut vip = simple_type("default", "Vip", "Vip");
        vip.bases = vec!["default::Person".into()];
        after.types.push(vip);

        let joined = diff_schema(&after, &schema_to_db_state(&before)).unwrap().join("\n");
        assert!(
            joined.contains("ALTER TABLE \"public\".\"Order\" DROP CONSTRAINT IF EXISTS \"Order_customer_fkey\""),
            "got:\n{joined}"
        );
        let settled = diff_schema_steps(&after, &schema_to_db_state(&after), &HashMap::new()).unwrap();
        assert!(settled.is_empty(), "nothing further once applied, got: {settled:?}");
    }

    #[test]
    fn test_new_table_with_plain_link_gets_its_fk_constraint() {
        // Regression guard: a brand-new table's `emit_create_table` only ever
        // emits a plain `uuid` column for a single link — the FK constraint
        // itself comes from Phase 6 (`emit_fk_diff`), which used to run only
        // for tables already present in `cur_tables`, silently skipping every
        // link on a table created in the same diff pass.
        let mut order = simple_type("default", "Order", "Order");
        order.links.push(LinkDescriptor {
            name: "customer".into(),
            target: "default::Person".into(),
            nullable: false,
            through: None,
            description: None,
            default_pyql: None,
            is_exclusive: false,
            is_readonly: false,
            rewrites: vec![],
            on_delete: vec![],
        });
        let schema = SchemaDescriptor {
            types: vec![order, simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("ADD CONSTRAINT \"Order_customer_fkey\" FOREIGN KEY (\"customer_id\") REFERENCES \"public\".\"Person\"(id)"),
            "new table's plain link must get its FK constraint in the same diff; got:\n{joined}"
        );
    }

    #[test]
    fn test_a_new_junction_table_is_created_before_its_target_fk() {
        // The emitted migration was unapplyable: Phase 6b's junction target
        // FK rendered ahead of the `CREATE TABLE` it constrains, so `apply`
        // died on `relation "perspective"."Report.tags" does not exist`.
        //
        // The ordering only broke for an owner whose table already exists
        // and whose columns are otherwise unchanged — adding a multi-link
        // to an interface is exactly that shape. Phase 4/5 then contributes
        // no DDL for the owner, so `StepBuilder` never opens its
        // `OpKey::Table` step, and Phase 7 opens it (carrying the junction's
        // `CREATE TABLE`) only *after* Phase 6b has already inserted the
        // `OpKey::ForeignKey` one. Against an empty database the same schema
        // ordered fine, which is why both states are checked here.
        use crate::schema::MultiLinkDescriptor;

        fn tags_multilink() -> MultiLinkDescriptor {
            MultiLinkDescriptor {
                name: "tags".into(),
                target: "resources::Tag".into(),
                through: None,
                nullable: true,
                description: None,
                default_pyql: None,
                on_delete: vec![],
                is_exclusive: false,
            }
        }

        let mut perspective = simple_type("perspective", "Perspective", "Perspective");
        perspective.abstract_ = true;
        perspective.materialized = true;

        let mut report = simple_type("perspective", "Report", "Report");
        report.interfaces = vec!["perspective::Perspective".into()];
        let mut brief = simple_type("perspective", "Brief", "Brief");
        brief.interfaces = vec!["perspective::Perspective".into()];

        let before = SchemaDescriptor {
            types: vec![perspective, report, brief, simple_type("resources", "Tag", "Tag")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };

        let mut after = before.clone();
        for td in &mut after.types {
            if td.module == "perspective" {
                td.multilinks.push(tags_multilink());
            }
        }

        for (label, current) in [
            ("an empty database", empty_state()),
            (
                "a database already carrying the owner tables",
                schema_to_db_state(&before),
            ),
        ] {
            let sql: Vec<String> = diff_schema_ops(&after, &current)
                .unwrap()
                .into_iter()
                .map(|op| op.sql)
                .collect();
            let joined = sql.join("\n");
            for owner in ["Report", "Brief"] {
                let create = sql
                    .iter()
                    .position(|s| s.contains(&format!("CREATE TABLE IF NOT EXISTS \"perspective\".\"{owner}.tags\"")))
                    .unwrap_or_else(|| panic!("no junction CREATE TABLE for {owner} against {label}; got:\n{joined}"));
                let add_fk = sql
                    .iter()
                    .position(|s| s.contains(&format!("ADD CONSTRAINT \"{owner}_tags_target_fkey\"")))
                    .unwrap_or_else(|| panic!("no junction target FK for {owner} against {label}; got:\n{joined}"));
                assert!(
                    create < add_fk,
                    "against {label}, \"{owner}.tags\" must be created (op {create}) \
                     before its target FK is added (op {add_fk}); got:\n{joined}"
                );
            }
        }
    }

    #[test]
    fn test_a_pointer_changing_kind_brackets_the_implementor_work_with_its_interface_view() {
        // An interface's property becoming a multi-link drops that column
        // from every implementor, and the interface's own view selects it
        // from all of them — so the view has to come down before the first
        // of those drops and go back up after the last one. The emitted
        // migration used to do neither, and `apply` died on the very first
        // statement with "cannot drop column required_components of table
        // ... because other objects depend on it".
        use crate::schema::MultiLinkDescriptor;

        let mut iface = simple_type("perspective", "BriefPreset", "BriefPreset");
        iface.abstract_ = true;
        iface.materialized = true;
        iface.properties.push(prop("required_components", "text[]", true));

        let implementors = ["SystemBriefPreset", "CustomBriefPreset"];
        let mut types = vec![iface];
        for name in implementors {
            let mut t = simple_type("perspective", name, name);
            t.interfaces = vec!["perspective::BriefPreset".into()];
            t.properties.push(prop("required_components", "text[]", true));
            types.push(t);
        }
        let before = SchemaDescriptor {
            types,
            ..SchemaDescriptor::default()
        };

        let mut after = before.clone();
        for td in &mut after.types {
            td.properties.retain(|p| p.name != "required_components");
            td.multilinks.push(MultiLinkDescriptor {
                name: "required_components".into(),
                target: "perspective::Component".into(),
                through: None,
                nullable: true,
                description: None,
                default_pyql: None,
                on_delete: vec![],
                is_exclusive: false,
            });
        }
        after.types.push(simple_type("perspective", "Component", "Component"));

        let sql: Vec<String> = diff_schema_ops(&after, &schema_to_db_state(&before))
            .unwrap()
            .into_iter()
            .map(|op| op.sql)
            .collect();
        let joined = sql.join("\n");
        let position = |needle: &str| {
            sql.iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("no statement containing {needle:?}; got:\n{joined}"))
        };
        let last_position = |needle: &str| {
            sql.iter()
                .rposition(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("no statement containing {needle:?}; got:\n{joined}"))
        };

        let create_view = position("CREATE VIEW \"perspective\".\"BriefPreset\"");
        assert_eq!(
            sql.iter()
                .filter(|s| s.contains("CREATE VIEW \"perspective\".\"BriefPreset\" AS"))
                .count(),
            1,
            "the view is rebuilt exactly once; got:\n{joined}"
        );
        for owner in implementors {
            let drop_column = position(&format!(
                "ALTER TABLE \"perspective\".\"{owner}\" DROP COLUMN IF EXISTS \"required_components\""
            ));
            let drop_view = sql[..drop_column]
                .iter()
                .rposition(|s| s.contains("DROP VIEW IF EXISTS \"perspective\".\"BriefPreset\";"))
                .unwrap_or_else(|| panic!("nothing drops the view before {owner}'s column drop; got:\n{joined}"));
            assert!(
                drop_view < drop_column && drop_column < create_view,
                "{owner}'s column drop (op {drop_column}) must sit between the view's \
                 teardown (op {drop_view}) and its rebuild (op {create_view}); got:\n{joined}"
            );
        }

        // The rebuilt view and its new link view both have to follow every
        // junction table they read.
        let create_link_view = position("CREATE VIEW \"perspective\".\"BriefPreset.required_components\"");
        let last_junction = last_position("CREATE TABLE IF NOT EXISTS \"perspective\".\"");
        assert!(
            last_junction < create_link_view,
            "the link view (op {create_link_view}) must follow every junction table \
             it unions (last at op {last_junction}); got:\n{joined}"
        );
    }

    #[test]
    fn test_an_existing_exclusive_multilink_junction_gains_its_unique_target() {
        use crate::schema::MultiLinkDescriptor;

        let mut person = simple_type("default", "Person", "Person");
        person.multilinks.push(MultiLinkDescriptor {
            name: "keys".into(),
            target: "default::Key".into(),
            through: None,
            nullable: false,
            description: None,
            default_pyql: None,
            on_delete: vec![],
            is_exclusive: true,
        });
        let schema = SchemaDescriptor {
            types: vec![person, simple_type("default", "Key", "Key")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let mut state = schema_to_db_state(&schema);
        assert!(diff_schema(&schema, &state).unwrap().is_empty());

        for table in state.tables.iter_mut().filter(|t| t.name == "Person.keys") {
            table.indexes.clear();
        }
        let joined = diff_schema(&schema, &state).unwrap().join("\n");
        assert!(
            joined.contains("CREATE UNIQUE INDEX IF NOT EXISTS \"Person.keys_target_key\" ON \"public\".\"Person.keys\" (\"target\")"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_cache_invalidate_trigger_not_duplicated_for_junction_through_type() {
        use crate::schema::MultiLinkDescriptor;

        let mut product = simple_type("default", "Product", "Product");
        product.multilinks.push(MultiLinkDescriptor {
            name: "tags".into(),
            target: "default::Tag".into(),
            through: Some("default::ProductTag".into()),
            nullable: false,
            description: None,
            default_pyql: None,
            on_delete: vec![],
            is_exclusive: false,
        });
        let mut junction = simple_type("default", "ProductTag", "Product.tags");
        junction.junction = true;

        let schema = SchemaDescriptor {
            types: vec![product, junction, simple_type("default", "Tag", "Tag")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let trigger_count = ops
            .iter()
            .filter(|op| op.contains("AFTER INSERT OR UPDATE OR DELETE ON \"public\".\"Product.tags\""))
            .count();
        assert_eq!(
            trigger_count, 1,
            "junction table's own td.table and the owning type's multilink both resolve to \
             the same physical table — must be deduped to one trigger, got {trigger_count} in: {ops:?}"
        );
    }

    fn person_with_junction_backed_spouse() -> SchemaDescriptor {
        let mut person = simple_type("default", "Person", "Person");
        person.links.push(LinkDescriptor {
            name: "spouse".into(),
            target: "default::Person".into(),
            nullable: true,
            through: Some("default::Marriage".into()),
            description: None,
            default_pyql: None,
            is_exclusive: true,
            is_readonly: false,
            rewrites: vec![],
            on_delete: vec![],
        });
        let mut junction = simple_type("default", "Marriage", "Person.spouse");
        junction.junction = true;

        SchemaDescriptor {
            types: vec![person, junction],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn test_junction_backed_single_link_creates_junction_table_from_scratch() {
        let schema = person_with_junction_backed_spouse();
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(
            !joined.contains("spouse_id"),
            "no {{name}}_id column/FK for a junction-backed link, got:\n{joined}"
        );
        assert!(
            joined.contains("CREATE TABLE IF NOT EXISTS \"public\".\"Person.spouse\""),
            "got:\n{joined}"
        );
        assert!(joined.contains("PRIMARY KEY (source)"), "got:\n{joined}");
        assert!(
            joined.contains("CREATE UNIQUE INDEX IF NOT EXISTS \"Person.spouse_target_key\" ON \"public\".\"Person.spouse\" (\"target\")"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_junction_backed_single_link_diff_is_idempotent_once_applied() {
        // Regression guard for the drop-detection gap called out in the
        // junction-backed-single-link plan: without including link-through
        // junction tables in the create-loop/drop-detection/cache-trigger
        // sets, the table would get created then immediately flagged for
        // drop as "unknown" on the very next diff. This models the DbState
        // a live Postgres introspection would report right after the
        // create-from-scratch ops above were actually applied.
        let schema = person_with_junction_backed_spouse();
        let state = DbState {
            schemas: vec![],
            tables: vec![
                DbTable {
                    schema: "default".into(),
                    name: "Person".into(),
                    columns: vec![
                        DbColumn {
                            name: "id".into(),
                            pg_type: "uuid".into(),
                            nullable: false,
                            is_generated: false,
                            column_default: Some("uuidv7()".into()),
                        },
                        DbColumn {
                            name: "name".into(),
                            pg_type: "text".into(),
                            nullable: true,
                            is_generated: false,
                            column_default: None,
                        },
                    ],
                    foreign_keys: vec![],
                    indexes: vec![],
                    checks: vec![],
                    triggers: vec!["pylon_cache_invalidate".into()],
                },
                DbTable {
                    schema: "default".into(),
                    name: "Person.spouse".into(),
                    columns: vec![
                        DbColumn {
                            name: "source".into(),
                            pg_type: "uuid".into(),
                            nullable: false,
                            is_generated: false,
                            column_default: None,
                        },
                        DbColumn {
                            name: "target".into(),
                            pg_type: "uuid".into(),
                            nullable: false,
                            is_generated: false,
                            column_default: None,
                        },
                        DbColumn {
                            name: "name".into(),
                            pg_type: "text".into(),
                            nullable: true,
                            is_generated: false,
                            column_default: None,
                        },
                    ],
                    foreign_keys: vec![
                        DbForeignKey {
                            constraint_name: "Person_spouse_source_fkey".into(),
                            local_column: "source".into(),
                            ref_schema: "default".into(),
                            ref_table: "Person".into(),
                        },
                        DbForeignKey {
                            constraint_name: "Person_spouse_target_fkey".into(),
                            local_column: "target".into(),
                            ref_schema: "default".into(),
                            ref_table: "Person".into(),
                        },
                    ],
                    indexes: vec![DbIndex {
                        name: "Person.spouse_target_key".into(),
                        is_unique: true,
                        method: "btree".into(),
                        columns: vec!["target".into()],
                        predicate: None,
                        key: None,
                    }],
                    checks: vec![],
                    triggers: vec!["pylon_cache_invalidate".into()],
                },
            ],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        assert!(
            ops.is_empty(),
            "already-migrated junction-backed single link must diff to no ops, got: {:?}",
            ops
        );
    }

    #[test]
    fn test_cache_invalidate_trigger_backfilled_on_pre_existing_table() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![], // pre-existing table, created before this feature shipped
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("CREATE OR REPLACE TRIGGER pylon_cache_invalidate\n    AFTER INSERT OR UPDATE OR DELETE ON \"public\".\"Person\""),
            "pre-existing table missing the trigger must get it backfilled; got:\n{joined}"
        );
    }

    #[test]
    fn test_cache_invalidate_trigger_not_dropped_when_already_present() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec!["pylon_cache_invalidate".into()],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        assert!(
            ops.iter()
                .all(|op| !op.contains("DROP TRIGGER") && !op.contains("pylon_cache_invalidate")),
            "already-present trigger must not be re-created or dropped; got: {:?}",
            ops
        );
    }

    #[test]
    fn test_no_ops_when_in_sync() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("default", "Person", "Person")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec!["pylon_cache_invalidate".into()],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        assert!(ops.is_empty(), "expected no ops, got: {:?}", ops);
    }

    #[test]
    fn test_add_column() {
        let mut td = simple_type("default", "Person", "Person");
        td.properties.push(prop("email", "text", true));
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        let joined = ops.join("\n");
        assert!(joined.contains("ADD COLUMN IF NOT EXISTS \"email\""), "got:\n{joined}");
    }

    #[test]
    fn test_property_type_change_emits_alter_column_type() {
        // A genuine type change (text -> int8) on an existing column must be
        // migrated, not silently left stale.
        let mut td = simple_type("default", "Person", "Person");
        td.properties.push(prop("rating", "int8", true));
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                    DbColumn {
                        name: "rating".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains(
                "ALTER TABLE \"public\".\"Person\" ALTER COLUMN \"rating\" TYPE int8 USING \"rating\"::int8;"
            ),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_a_column_moving_between_enums_converts_through_text() {
        // PostgreSQL has no enum-to-enum cast, so the direct one the diff used
        // to emit aborted the migration outright: `cannot cast type "Method"[]
        // to "HttpMethod"[]`. Renaming an enum is the ordinary way to reach
        // this.
        let mut td = simple_type("default", "Person", "Person");
        td.properties.push(prop("verb", "\"public\".\"HttpMethod\"", true));
        let schema = SchemaDescriptor {
            types: vec![td],
            enums: vec![crate::schema::EnumDescriptor {
                name: "HttpMethod".into(),
                module: "default".into(),
                members: vec!["GET".into(), "POST".into()],
            }],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "verb".into(),
                        pg_type: "\"public\".\"Method\"".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let joined = diff_schema(&schema, &state).unwrap().join("\n");
        assert!(
            joined.contains(r#"USING "verb"::text::"public"."HttpMethod";"#),
            "the conversion should go through text:\n{joined}"
        );
    }

    #[test]
    fn test_a_column_default_is_dropped_before_its_type_changes() {
        // Postgres checks the existing DEFAULT against the new type before any
        // later `SET DEFAULT` can replace it: "default for column ... cannot
        // be cast automatically". The drop has to come first.
        let mut td = simple_type("default", "Person", "Person");
        let mut rating = prop("rating", "int8", true);
        rating.default_sql = Some("'1'".into());
        td.properties.push(rating);
        let schema = SchemaDescriptor {
            types: vec![td],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "rating".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: Some("'x'::text".into()),
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let joined = diff_schema(&schema, &state).unwrap().join("\n");
        let Some(drop) = joined.find(r#"ALTER COLUMN "rating" DROP DEFAULT;"#) else {
            panic!("the default should be dropped:\n{joined}");
        };
        let Some(retype) = joined.find(r#"ALTER COLUMN "rating" TYPE int8"#) else {
            panic!("the type should change:\n{joined}");
        };
        assert!(drop < retype, "the drop must come first:\n{joined}");
    }

    #[test]
    fn test_property_type_change_surfaces_a_required_cast_expression_step() {
        let mut td = simple_type("default", "Person", "Person");
        td.properties.push(prop("rating", "int8", true));
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                    DbColumn {
                        name: "rating".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        let steps = diff_schema_steps(&schema, &state, &HashMap::new()).unwrap();
        let step = steps
            .iter()
            .find(|s| matches!(&s.op_key, OpKey::Table(m, t) if m == "default" && t == "Person"))
            .expect("expected an alter step for Person");

        assert_eq!(step.required_input.len(), 1, "got: {:?}", step.required_input);
        let input = &step.required_input[0];
        assert_eq!(input.placeholder, "cast_expr__rating");
        assert_eq!(input.default_expr, "\"rating\"::int8");
        assert_eq!(input.type_name, "default::Person");

        let placeholder_token = format!("\\({})", input.placeholder);
        assert!(
            step.ddl.iter().any(|op| op.sql.contains(&placeholder_token)),
            "expected the placeholder token in the step's DDL, got: {:?}",
            step.ddl.iter().map(|op| &op.sql).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_equivalent_base_type_spelling_is_not_a_diff() {
        // format_type() reports Postgres's own canonical alias spelling
        // (int8 -> bigint, timestamptz -> timestamp with time zone, ...) —
        // comparing against that verbatim would treat every existing
        // column as "changed" on every diff. Confirms the alias table
        // avoids that false positive.
        let mut td = simple_type("default", "Person", "Person");
        td.properties.push(prop("age", "int8", true));
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                    DbColumn {
                        name: "age".into(),
                        pg_type: "bigint".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec!["pylon_cache_invalidate".into()],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        assert!(
            ops.iter().all(|op| !op.contains("ALTER COLUMN")),
            "expected no ALTER COLUMN ops, got: {:?}",
            ops
        );
    }

    #[test]
    fn test_check_the_schema_no_longer_declares_is_dropped() {
        // A check's name hashes its predicate, so editing one leaves the old
        // constraint in place beside the new — and both would have to hold.
        let mut person = simple_type("default", "Person", "Person");
        person.properties = vec![prop("id", "uuid", false)];
        let schema = SchemaDescriptor {
            types: vec![person],
            ..SchemaDescriptor::default()
        };
        let state = DbState {
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![DbColumn {
                    name: "id".into(),
                    pg_type: "uuid".into(),
                    nullable: false,
                    is_generated: false,
                    column_default: None,
                }],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![
                    DbCheck {
                        constraint_name: "Person_name_deadbeef_check".into(),
                    },
                    DbCheck {
                        constraint_name: "a_hand_written_check".into(),
                    },
                ],
                triggers: vec![],
            }],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            joined.contains("DROP CONSTRAINT IF EXISTS \"Person_name_deadbeef_check\""),
            "got:\n{joined}"
        );
        assert!(
            !joined.contains("a_hand_written_check"),
            "a constraint Pylon did not name is left alone:\n{joined}"
        );
    }

    #[test]
    fn test_a_retyped_column_loses_its_checks_before_the_type_changes() {
        // A `MaxLen(16)` `str` property becoming an enum. PostgreSQL
        // re-validates every constraint on a column as part of changing its
        // type, so `char_length("platform") <= 16` — written over `text` —
        // is evaluated against the enum and the whole migration fails with
        // "function char_length(public.ClientPlatform) does not exist". The
        // drop used to be grouped with Phase 11.9's and emitted after.
        let mut release = simple_type("default", "ClientRelease", "ClientRelease");
        release.properties = vec![
            prop("id", "uuid", false),
            prop("platform", "public.\"ClientPlatform\"", false),
        ];
        let schema = SchemaDescriptor {
            types: vec![release],
            enums: vec![EnumDescriptor {
                name: "ClientPlatform".into(),
                module: "default".into(),
                members: vec!["Android".into(), "IOS".into()],
            }],
            ..SchemaDescriptor::default()
        };
        let state = DbState {
            tables: vec![DbTable {
                schema: "default".into(),
                name: "ClientRelease".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: None,
                    },
                    DbColumn {
                        name: "platform".into(),
                        pg_type: "text".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![DbCheck {
                    constraint_name: "ClientRelease_platform_1ba6036d_check".into(),
                }],
                triggers: vec![],
            }],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let sqls: Vec<&str> = ops.iter().map(|op| op.sql.as_str()).collect();
        let drop_at = sqls
            .iter()
            .position(|sql| sql.contains("DROP CONSTRAINT IF EXISTS \"ClientRelease_platform_1ba6036d_check\""))
            .unwrap_or_else(|| panic!("the stale check is never dropped:\n{}", sqls.join("\n")));
        let retype_at = sqls
            .iter()
            .position(|sql| sql.contains("ALTER COLUMN \"platform\" TYPE"))
            .unwrap_or_else(|| panic!("the column is never retyped:\n{}", sqls.join("\n")));
        assert!(
            drop_at < retype_at,
            "the check has to come off before the type changes:\n{}",
            sqls.join("\n")
        );
        assert_eq!(
            sqls.iter()
                .filter(|sql| sql.contains("\"ClientRelease_platform_1ba6036d_check\""))
                .count(),
            1,
            "Phase 11.9 should not drop it a second time:\n{}",
            sqls.join("\n")
        );
    }

    #[test]
    fn test_a_check_dropped_for_a_retype_is_added_back_afterwards() {
        // The check is on `name` and the type change is on `code`, so the
        // schema still declares it — dropping every check on the table (the
        // name is all a `DbCheck` carries, so there is no telling which
        // columns a predicate reads) only works if the survivors go back on.
        let mut person = simple_type("default", "Person", "Person");
        let mut name = prop("name", "text", true);
        name.check_constraints = vec!["char_length(\"name\") <= 16".into()];
        person.properties = vec![prop("id", "uuid", false), name, prop("code", "int8", true)];
        let schema = SchemaDescriptor {
            types: vec![person],
            ..SchemaDescriptor::default()
        };
        let col = |name: &str, pg_type: &str| DbColumn {
            name: name.into(),
            pg_type: pg_type.into(),
            nullable: true,
            is_generated: false,
            column_default: None,
        };
        // The name the differ's own emitter would have given it, so that the
        // re-add is recognisably the same constraint rather than a second one.
        let cname = crate::export::check_constraints(&schema).unwrap()[0].2.clone();
        let state = DbState {
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![col("id", "uuid"), col("name", "text"), col("code", "text")],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![DbCheck {
                    constraint_name: cname.clone(),
                }],
                triggers: vec![],
            }],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let sqls: Vec<&str> = ops.iter().map(|op| op.sql.as_str()).collect();
        let joined = sqls.join("\n");
        let drop_at = sqls
            .iter()
            .position(|sql| sql.contains(&format!("DROP CONSTRAINT IF EXISTS \"{cname}\"")))
            .unwrap_or_else(|| panic!("the check is never dropped:\n{joined}"));
        let add_at = sqls
            .iter()
            .position(|sql| sql.contains(&format!("ADD CONSTRAINT \"{cname}\"")))
            .unwrap_or_else(|| panic!("the check is never put back:\n{joined}"));
        let retype_at = sqls
            .iter()
            .position(|sql| sql.contains("ALTER COLUMN \"code\" TYPE"))
            .unwrap_or_else(|| panic!("the column is never retyped:\n{joined}"));
        assert!(
            drop_at < retype_at && retype_at < add_at,
            "drop, retype, re-add — in that order:\n{joined}"
        );
    }

    #[test]
    fn test_changed_scalar_domain_checks_are_reconciled() {
        use crate::schema::ScalarDescriptor;
        let schema = SchemaDescriptor {
            scalars: vec![ScalarDescriptor {
                name: "EmailStr".into(),
                module: "default".into(),
                base: "Str".into(),
                pg_type: "text".into(),
                check_constraints: vec!["char_length(VALUE) <= 320".into()],
                is_sequence: false,
            }],
            ..SchemaDescriptor::default()
        };
        let state = DbState {
            domains: vec![DbDomain {
                schema: "default".into(),
                name: "EmailStr".into(),
                checks: vec!["EmailStr_stale000_check".into()],
            }],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("DROP CONSTRAINT"), "the old set is cleared:\n{joined}");
        assert!(
            joined.contains("ADD CONSTRAINT") && joined.contains("char_length(VALUE) <= 320"),
            "the new set is added:\n{joined}"
        );
    }

    #[test]
    fn test_demoting_an_interface_to_a_mixin_drops_its_view() {
        // A mixin is flattened onto its implementors and has no relation of
        // its own, so the view the interface had must go with it.
        let mut individual = simple_type("default", "Individual", "Individual");
        individual.properties = vec![prop("id", "uuid", false)];
        let schema = SchemaDescriptor {
            types: vec![individual],
            ..SchemaDescriptor::default()
        };
        let state = DbState {
            tables: vec![],
            views: vec![DbView {
                schema: "public".into(),
                name: "Account".into(),
                body_hash: "whatever".into(),
            }],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            joined.contains("DROP VIEW IF EXISTS \"public\".\"Account\""),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_registered_scalar_domain_adoption_drops_and_recreates_dependent_interface_view() {
        // A property switching to a registered custom scalar's own DOMAIN
        // (PropertyDescriptor.column_type) on a table an interface view
        // selects from must drop that view before the ALTER (Postgres
        // refuses to retype a column a view depends on) and recreate it
        // afterward — not silently fail, and not leave the view missing.
        use crate::schema::ScalarDescriptor;

        let mut account = simple_type("default", "Account", "Account");
        account.abstract_ = true;
        account.materialized = true;
        account.properties = vec![prop("id", "uuid", false), prop("email", "text", false)];
        account.properties[1].column_type = Some("\"public\".\"Email\"".into());

        let mut individual = simple_type("default", "Individual", "Individual");
        individual.interfaces = vec!["default::Account".into()];
        individual.properties = vec![prop("id", "uuid", false), prop("email", "text", false)];
        individual.properties[1].column_type = Some("\"public\".\"Email\"".into());

        let schema = SchemaDescriptor {
            types: vec![account, individual],
            scalars: vec![ScalarDescriptor {
                name: "Email".into(),
                module: "default".into(),
                base: "Str".into(),
                pg_type: "text".into(),
                check_constraints: vec!["value ~ '@'".into()],
                is_sequence: false,
            }],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };

        // The view's own SELECT text never mentions column types, so its
        // hash is unaffected by this migration — matching that hash in
        // `current` is what makes this the "rebuilt only because a column
        // underneath it moved" case, which Phase 10 would otherwise skip.
        let view_ddl = crate::export::interface_view_ddl_with_names(&schema)
            .into_iter()
            .find(|(_, n, _)| n == "Account")
            .unwrap()
            .2;

        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Individual".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "email".into(),
                        pg_type: "text".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec!["pylon_cache_invalidate".into()],
            }],
            views: vec![DbView {
                schema: "default".into(),
                name: "Account".into(),
                body_hash: ddl_hash(&view_ddl),
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        // Migration mode (`diff_schema_ops`, what `pylon migration create`
        // uses) — unlike watch mode, this respects the interface view's
        // unchanged DDL hash and doesn't redundantly re-emit it.
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        let drop_pos = joined
            .find("DROP VIEW IF EXISTS \"public\".\"Account\"")
            .unwrap_or_else(|| panic!("missing DROP VIEW; got:\n{joined}"));
        let alter_pos = joined
            .find("ALTER TABLE \"public\".\"Individual\" ALTER COLUMN \"email\" TYPE \"public\".\"Email\"")
            .unwrap_or_else(|| panic!("missing ALTER COLUMN TYPE; got:\n{joined}"));
        let create_pos = joined
            .rfind("CREATE VIEW \"public\".\"Account\"")
            .unwrap_or_else(|| panic!("missing CREATE VIEW; got:\n{joined}"));
        assert!(drop_pos < alter_pos, "DROP VIEW must precede the ALTER; got:\n{joined}");
        assert!(
            alter_pos < create_pos,
            "CREATE VIEW must follow the ALTER; got:\n{joined}"
        );
        assert_eq!(
            joined.matches("CREATE VIEW \"public\".\"Account\"").count(),
            1,
            "view must be recreated exactly once, not duplicated by Phase 10; got:\n{joined}"
        );
    }

    fn exclusive_email_account_schema(implementor_names: &[&str]) -> SchemaDescriptor {
        let mut account = simple_type("default", "Account", "Account");
        account.abstract_ = true;
        account.materialized = true;
        account.properties = vec![prop("id", "uuid", false), prop("email", "text", false)];
        account.properties[1].is_exclusive = true;

        let mut types = vec![account];
        for name in implementor_names {
            let mut t = simple_type("default", name, name);
            t.interfaces = vec!["default::Account".into()];
            t.properties = vec![prop("id", "uuid", false), prop("email", "text", false)];
            t.properties[1].is_exclusive = true;
            types.push(t);
        }
        SchemaDescriptor {
            types,
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn test_new_implementor_added_to_existing_interface_gets_exclusive_triggers_retroactively() {
        // `Individual` already exists (with its own triggers already
        // applied by a prior migration); `Organization` is a brand new
        // implementor of the same interface — it must get the cross-table
        // exclusive trigger from the moment its table is created, and
        // `Individual`'s already-present triggers must not be re-emitted.
        let schema = exclusive_email_account_schema(&["Individual", "Organization"]);
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Individual".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "email".into(),
                        pg_type: "text".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![
                    "pylon_cache_invalidate".into(),
                    "_excl_Account_email_ins".into(),
                    "_excl_Account_email_upd".into(),
                ],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            joined.contains(
                "CREATE CONSTRAINT TRIGGER \"_excl_Account_email_ins\"\nAFTER INSERT ON \"public\".\"Organization\""
            ),
            "the new implementor must get the exclusive trigger; got:\n{joined}"
        );
        assert!(
            !joined.contains("ON \"public\".\"Individual\""),
            "the already-migrated implementor's existing triggers must not be re-emitted; got:\n{joined}"
        );
    }

    #[test]
    fn test_the_shared_exclusive_guard_function_precedes_every_implementors_trigger() {
        // One guard function serves every implementor, so it is emitted with
        // a single one of them -- and that has to be whichever implementor's
        // step renders first. `Individual` is declared first but links to
        // `Organization`, so topological order creates `Organization`'s table
        // (and its trigger) ahead of it.
        let mut schema = exclusive_email_account_schema(&["Individual", "Organization"]);
        let individual = schema
            .types
            .iter_mut()
            .find(|t| t.name == "Individual")
            .expect("Individual is in the schema");
        individual.links.push(LinkDescriptor {
            name: "employer".into(),
            target: "default::Organization".into(),
            nullable: false,
            through: None,
            description: None,
            default_pyql: None,
            is_exclusive: false,
            is_readonly: false,
            rewrites: vec![],
            on_delete: vec![],
        });

        let ops = diff_schema_ops(&schema, &DbState::default()).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        let function_pos = joined
            .find("CREATE OR REPLACE FUNCTION \"public\".\"_excl_Account_email\"")
            .unwrap_or_else(|| panic!("missing the guard function; got:\n{joined}"));
        let first_trigger_pos = joined
            .find("CREATE CONSTRAINT TRIGGER \"_excl_Account_email_ins\"")
            .unwrap_or_else(|| panic!("missing the exclusive triggers; got:\n{joined}"));
        assert!(
            function_pos < first_trigger_pos,
            "the guard function must be defined before the first trigger naming it; got:\n{joined}"
        );
        assert_eq!(
            joined
                .matches("CREATE OR REPLACE FUNCTION \"public\".\"_excl_Account_email\"")
                .count(),
            1,
            "the guard function must be emitted exactly once; got:\n{joined}"
        );
    }

    #[test]
    fn test_removing_exclusivity_drops_the_cross_table_triggers() {
        // The target schema no longer marks `email` exclusive at all (the
        // user removed `Exclusive` from the interface) — both the INSERT
        // and UPDATE constraint triggers on every implementor must be
        // dropped, matching any other trigger's removal.
        let mut schema = exclusive_email_account_schema(&["Individual"]);
        for t in &mut schema.types {
            for p in &mut t.properties {
                if p.name == "email" {
                    p.is_exclusive = false;
                }
            }
        }
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Individual".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "email".into(),
                        pg_type: "text".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![
                    "pylon_cache_invalidate".into(),
                    "_excl_Account_email_ins".into(),
                    "_excl_Account_email_upd".into(),
                ],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        let ops = diff_schema_ops(&schema, &state).unwrap();
        let joined = ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            joined.contains("DROP TRIGGER IF EXISTS \"_excl_Account_email_ins\" ON \"public\".\"Individual\""),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("DROP TRIGGER IF EXISTS \"_excl_Account_email_upd\" ON \"public\".\"Individual\""),
            "got:\n{joined}"
        );
        assert!(
            !joined.contains("DROP TRIGGER IF EXISTS \"pylon_cache_invalidate\""),
            "unrelated triggers must not be touched; got:\n{joined}"
        );
    }

    #[test]
    fn test_new_enum() {
        let schema = SchemaDescriptor {
            types: vec![],
            scalars: vec![],
            enums: vec![EnumDescriptor {
                name: "Status".into(),
                module: "default".into(),
                members: vec!["Active".into(), "Inactive".into()],
            }],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("CREATE TYPE \"public\".\"Status\" AS ENUM"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_drop_table() {
        let schema = SchemaDescriptor {
            types: vec![],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "OldType".into(),
                columns: vec![],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("DROP TABLE IF EXISTS \"public\".\"OldType\" CASCADE"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_index_on_existing_table_is_concurrently() {
        use crate::schema::VectorIndexDescriptor;
        let mut td = simple_type("default", "Post", "Post");
        td.vector_indexes.push(VectorIndexDescriptor {
            index_name: None,
            pointers: vec!["name".into()],
            model: "test".into(),
            metric: "cosine".into(),
            dimensions: 1536,
        });
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        // The table already exists in the DB (pre-existing).
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Post".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };
        let ops = diff_schema_ops(&schema, &state).unwrap();
        let idx_op = ops.iter().find(|op| op.sql.contains("hnsw")).unwrap();
        assert!(
            idx_op.non_transactional,
            "index on pre-existing table should be non-transactional"
        );
        assert!(
            idx_op.sql.contains("CONCURRENTLY"),
            "should use CONCURRENTLY: {}",
            idx_op.sql
        );
    }

    #[test]
    fn test_required_extensions_empty_without_vector_indexes() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("default", "Post", "Post")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert!(required_extensions(&schema).is_empty());
    }

    #[test]
    fn test_missing_extension_ddl_when_vector_index_present_and_not_yet_installed() {
        use crate::schema::VectorIndexDescriptor;
        let mut td = simple_type("default", "Post", "Post");
        td.vector_indexes.push(VectorIndexDescriptor {
            index_name: None,
            pointers: vec!["name".into()],
            model: "test".into(),
            metric: "cosine".into(),
            dimensions: 1536,
        });
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        assert_eq!(required_extensions(&schema), vec!["vector"]);

        let ddl = missing_extension_ddl(&schema, &DbState::default());
        assert_eq!(ddl, vec!["CREATE EXTENSION IF NOT EXISTS \"vector\";".to_string()]);

        let already_installed = DbState {
            extensions: vec!["vector".into()],
            ..DbState::default()
        };
        assert!(missing_extension_ddl(&schema, &already_installed).is_empty());
    }

    #[test]
    fn test_index_on_new_table_is_transactional() {
        use crate::schema::VectorIndexDescriptor;
        let mut td = simple_type("default", "Post", "Post");
        td.vector_indexes.push(VectorIndexDescriptor {
            index_name: None,
            pointers: vec!["name".into()],
            model: "test".into(),
            metric: "cosine".into(),
            dimensions: 1536,
        });
        let schema = SchemaDescriptor {
            types: vec![td],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        // Table does NOT exist in the DB → it's new.
        let ops = diff_schema_ops(&schema, &empty_state()).unwrap();
        let idx_op = ops.iter().find(|op| op.sql.contains("hnsw")).unwrap();
        assert!(!idx_op.non_transactional, "index on new table should be transactional");
        assert!(
            !idx_op.sql.contains("CONCURRENTLY"),
            "should NOT use CONCURRENTLY: {}",
            idx_op.sql
        );
    }

    fn sequence_scalar(module: &str, name: &str) -> crate::schema::ScalarDescriptor {
        crate::schema::ScalarDescriptor {
            name: name.into(),
            module: module.into(),
            base: "Sequence".into(),
            pg_type: "int8".into(),
            check_constraints: vec![],
            is_sequence: true,
        }
    }

    #[test]
    fn test_new_sequence_creates_sequence_and_domain() {
        let schema = SchemaDescriptor {
            types: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            scalars: vec![sequence_scalar("default", "OrderNumber")],
            ..Default::default()
        };
        let ops = diff_schema(&schema, &empty_state()).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("CREATE SEQUENCE IF NOT EXISTS \"public\".\"OrderNumber_seq\""),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("CREATE DOMAIN \"public\".\"OrderNumber\" AS int8"),
            "got:\n{joined}"
        );
        // Sequence must precede domain
        let seq_pos = joined.find("CREATE SEQUENCE").unwrap();
        let dom_pos = joined.find("CREATE DOMAIN").unwrap();
        assert!(seq_pos < dom_pos, "sequence must be created before domain");
    }

    #[test]
    fn test_no_ops_sequence_already_exists() {
        let schema = SchemaDescriptor {
            types: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            scalars: vec![sequence_scalar("default", "OrderNumber")],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            domains: vec![DbDomain {
                schema: "default".into(),
                name: "OrderNumber".into(),
                checks: vec![],
            }],
            sequences: vec![DbSequence {
                schema: "default".into(),
                name: "OrderNumber_seq".into(),
            }],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        assert!(
            ops.is_empty(),
            "expected no ops when sequence and domain exist, got: {:?}",
            ops
        );
    }

    #[test]
    fn test_drop_removed_sequence() {
        let schema = SchemaDescriptor {
            types: vec![],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            domains: vec![DbDomain {
                schema: "default".into(),
                name: "OrderNumber".into(),
                checks: vec![],
            }],
            sequences: vec![DbSequence {
                schema: "default".into(),
                name: "OrderNumber_seq".into(),
            }],
            ..DbState::default()
        };
        let ops = diff_schema(&schema, &state).unwrap();
        let joined = ops.join("\n");
        assert!(
            joined.contains("DROP DOMAIN IF EXISTS \"public\".\"OrderNumber\""),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("DROP SEQUENCE IF EXISTS \"public\".\"OrderNumber_seq\""),
            "got:\n{joined}"
        );
    }

    // ── MigrationStep grouping ───────────────────────────────────────────────

    #[test]
    fn test_diff_schema_steps_groups_multiple_column_changes_into_one_alter_step() {
        let mut person = simple_type("default", "Person", "Person");
        person.properties.push(prop("nickname", "text", true));
        person.properties.push(prop("age", "int8", true));
        let schema = SchemaDescriptor {
            types: vec![person],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec!["pylon_cache_invalidate".into()],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        let steps = diff_schema_steps(&schema, &state, &HashMap::new()).unwrap();
        let table_steps: Vec<&MigrationStep> = steps
            .iter()
            .filter(|s| matches!(&s.op_key, OpKey::Table(m, t) if m == "default" && t == "Person"))
            .collect();
        assert_eq!(
            table_steps.len(),
            1,
            "two new columns on the same table must produce one step, got: {:?}",
            steps.iter().map(|s| &s.prompt).collect::<Vec<_>>()
        );
        assert_eq!(table_steps[0].verb, Verb::Alter);
        assert_eq!(table_steps[0].prompt, "did you alter object type 'default::Person'?");
        assert_eq!(
            table_steps[0].ddl.len(),
            2,
            "expected one ADD COLUMN per new property, got: {:?}",
            table_steps[0].ddl.iter().map(|d| &d.sql).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_diff_schema_steps_new_table_is_one_create_step_including_its_trigger() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("catalog", "Product", "Product")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let steps = diff_schema_steps(&schema, &empty_state(), &HashMap::new()).unwrap();
        let table_steps: Vec<&MigrationStep> = steps
            .iter()
            .filter(|s| matches!(&s.op_key, OpKey::Table(m, t) if m == "catalog" && t == "Product"))
            .collect();
        assert_eq!(
            table_steps.len(),
            1,
            "got steps: {:?}",
            steps.iter().map(|s| &s.prompt).collect::<Vec<_>>()
        );
        assert_eq!(table_steps[0].verb, Verb::Create);
        assert_eq!(table_steps[0].prompt, "did you create object type 'catalog::Product'?");

        // The cache-invalidation trigger for a brand new table must fold
        // into this same create step, not a separate one (Phase 11.5).
        let joined: String = table_steps[0]
            .ddl
            .iter()
            .map(|d| d.sql.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("CREATE TABLE IF NOT EXISTS \"catalog\".\"Product\""),
            "got:\n{joined}"
        );
        assert!(joined.contains("pylon_cache_invalidate"), "got:\n{joined}");
    }

    #[test]
    fn test_guidance_bans_a_rejected_type_rename_candidate() {
        let schema = SchemaDescriptor {
            types: vec![simple_type("default", "Customer", "Customer")],
            scalars: vec![],
            enums: vec![],
            named_tuples: vec![],
            globals: vec![],
            functions: vec![],
            aliases: vec![],
            channels: vec![],
            ..Default::default()
        };
        let state = DbState {
            schemas: vec!["default".into()],
            tables: vec![DbTable {
                schema: "default".into(),
                name: "Person".into(),
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        pg_type: "uuid".into(),
                        nullable: false,
                        is_generated: false,
                        column_default: Some("uuidv7()".into()),
                    },
                    DbColumn {
                        name: "name".into(),
                        pg_type: "text".into(),
                        nullable: true,
                        is_generated: false,
                        column_default: None,
                    },
                ],
                foreign_keys: vec![],
                indexes: vec![],
                checks: vec![],
                triggers: vec![],
            }],
            enums: vec![],
            domains: vec![],
            ..DbState::default()
        };

        let candidates = detect_type_renames(&schema, &state, &Guidance::default());
        assert_eq!(
            candidates.len(),
            1,
            "expected Person -> Customer to be proposed as a rename"
        );

        let mut guidance = Guidance::default();
        guidance.banned_type_renames.insert((
            "default".to_string(),
            "Person".to_string(),
            "default".to_string(),
            "Customer".to_string(),
        ));
        let candidates = detect_type_renames(&schema, &state, &guidance);
        assert!(
            candidates.is_empty(),
            "a banned rename candidate must not be re-proposed"
        );
    }

    // ── Enum rebuilds ───────────────────────────────────────────────────────

    /// A schema with one enum and one type holding it, as `prop_type` (so a
    /// caller can ask for the array form).
    fn enum_schema(members: &[&str], prop_type: &str) -> SchemaDescriptor {
        let mut holder = simple_type("default", "Entry", "Entry");
        holder.properties = vec![prop("id", "uuid", false), prop("status", prop_type, true)];
        SchemaDescriptor {
            types: vec![holder],
            enums: vec![EnumDescriptor {
                name: "Status".into(),
                module: "default".into(),
                members: members.iter().map(|m| m.to_string()).collect(),
            }],
            ..Default::default()
        }
    }

    fn sql_of(ops: &[DiffOp]) -> String {
        ops.iter().map(|op| op.sql.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// Byte offset of `needle`, or a panic naming the SQL that was produced.
    fn at(joined: &str, needle: &str) -> usize {
        joined
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?}; got:\n{joined}"))
    }

    #[test]
    fn test_enum_gaining_members_still_alters_in_place() {
        let before = enum_schema(&["Active", "Inactive"], "\"public\".\"Status\"");
        let after = enum_schema(&["Active", "Inactive", "Pending", "Closed"], "\"public\".\"Status\"");

        let joined = sql_of(&diff_schema_ops(&after, &schema_to_db_state(&before)).unwrap());
        assert!(
            joined.contains("ALTER TYPE \"public\".\"Status\" ADD VALUE IF NOT EXISTS 'Pending';"),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("ALTER TYPE \"public\".\"Status\" ADD VALUE IF NOT EXISTS 'Closed';"),
            "got:\n{joined}"
        );
        // Appending is the case PostgreSQL does in place — nothing is rebuilt.
        assert!(!joined.contains("RENAME TO \"Status__pylon_old\""), "got:\n{joined}");
        assert!(!joined.contains("DROP TYPE"), "got:\n{joined}");
    }

    #[test]
    fn test_enum_losing_a_member_rebuilds_the_type_in_order() {
        // The jaldis case: six values added and three dropped in one edit.
        // Before this, the diff emitted only the ADD VALUEs and left the
        // database holding members the schema no longer declared.
        let before = enum_schema(
            &["Collaboration", "Communication", "Membership"],
            "\"public\".\"Status\"",
        );
        let after = enum_schema(&["Member", "Partner", "Supplier"], "\"public\".\"Status\"");

        let joined = sql_of(&diff_schema_ops(&after, &schema_to_db_state(&before)).unwrap());

        let rename = at(
            &joined,
            "ALTER TYPE \"public\".\"Status\" RENAME TO \"Status__pylon_old\";",
        );
        let create = at(
            &joined,
            "CREATE TYPE \"public\".\"Status\" AS ENUM ('Member', 'Partner', 'Supplier');",
        );
        let drop_default = at(
            &joined,
            "ALTER TABLE \"public\".\"Entry\" ALTER COLUMN \"status\" DROP DEFAULT;",
        );
        let convert = at(
            &joined,
            "ALTER TABLE \"public\".\"Entry\" ALTER COLUMN \"status\" TYPE \"public\".\"Status\" USING",
        );
        let drop_old = at(&joined, "DROP TYPE \"public\".\"Status__pylon_old\";");

        assert!(
            rename < create && create < drop_default && drop_default < convert && convert < drop_old,
            "statements out of order; got:\n{joined}"
        );
        // ADD VALUE cannot express this, so it must not appear at all.
        assert!(!joined.contains("ADD VALUE"), "got:\n{joined}");
    }

    #[test]
    fn test_enum_reordering_members_rebuilds_the_type() {
        // Order is part of the type's meaning: `ORDER BY` on an enum column
        // sorts by `pg_enum.enumsortorder`, and ADD VALUE only appends — so a
        // reorder is only reachable by building the type afresh.
        let before = enum_schema(&["Active", "Inactive"], "\"public\".\"Status\"");
        let after = enum_schema(&["Inactive", "Active"], "\"public\".\"Status\"");

        let joined = sql_of(&diff_schema_ops(&after, &schema_to_db_state(&before)).unwrap());
        assert!(
            joined.contains("CREATE TYPE \"public\".\"Status\" AS ENUM ('Inactive', 'Active');"),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("DROP TYPE \"public\".\"Status__pylon_old\";"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_enum_rebuild_converts_an_array_column_through_a_text_array() {
        let before = enum_schema(&["Active", "Inactive", "Gone"], "\"public\".\"Status\"[]");
        let after = enum_schema(&["Active", "Inactive"], "\"public\".\"Status\"[]");

        let joined = sql_of(&diff_schema_ops(&after, &schema_to_db_state(&before)).unwrap());
        assert!(
            joined.contains(
                "ALTER COLUMN \"status\" TYPE \"public\".\"Status\"[] \
                 USING \"status\"::text[]::\"public\".\"Status\"[];"
            ),
            "got:\n{joined}"
        );
    }

    #[test]
    fn test_enum_rebuild_offers_the_conversion_as_a_required_input() {
        // The one thing a schema cannot state is what a dropped member's rows
        // should become, so the diff asks instead of guessing — the same
        // mechanism a property's type change already uses.
        let before = enum_schema(&["Active", "Inactive", "Membership"], "\"public\".\"Status\"");
        let after = enum_schema(&["Active", "Inactive"], "\"public\".\"Status\"");

        let steps = diff_schema_steps(&after, &schema_to_db_state(&before), &HashMap::new()).unwrap();
        let step = steps
            .iter()
            .find(|s| s.object_desc == "scalar type 'default::Status'")
            .unwrap_or_else(|| panic!("no step for the enum; got: {:?}", steps));

        assert_eq!(step.required_input.len(), 1, "got: {:?}", step.required_input);
        let input = &step.required_input[0];
        assert_eq!(input.default_expr, "\"status\"::text::\"public\".\"Status\"");
        assert_eq!(input.type_name, "default::Entry");
        assert!(input.prompt.contains("'status'"), "got: {}", input.prompt);

        // Unresolved, the step still carries the placeholder; resolved with no
        // override, it falls back to the cast through text.
        assert!(
            step.ddl
                .iter()
                .any(|op| op.sql.contains(&format!("\\({})", input.placeholder))),
            "got: {:?}",
            step.ddl
        );
        let resolved = sql_of(&step.resolved_ddl(&HashMap::new()));
        assert!(
            resolved.contains("USING \"status\"::text::\"public\".\"Status\";"),
            "got:\n{resolved}"
        );

        // And an override is what carries a real mapping for the dropped
        // member, which is the whole point of asking.
        let mapped = step.resolved_ddl(&HashMap::from([(
            input.placeholder.clone(),
            "(CASE WHEN \"status\"::text = 'Membership' THEN 'Active' ELSE \"status\"::text END)::\"public\".\"Status\""
                .to_string(),
        )]));
        assert!(
            sql_of(&mapped).contains("THEN 'Active' ELSE \"status\"::text END)"),
            "got:\n{}",
            sql_of(&mapped)
        );
    }

    #[test]
    fn test_enum_rebuild_restores_the_column_default() {
        // The DROP DEFAULT is forced ("default for column … cannot be cast
        // automatically"), so the rebuild owes the column its default back —
        // taken from the declaration, since a default naming a dropped member
        // is exactly what a rebuild has to change.
        let before = enum_schema(&["Active", "Inactive", "Gone"], "\"public\".\"Status\"");
        let mut after = enum_schema(&["Active", "Inactive"], "\"public\".\"Status\"");
        after.types[0].properties[1].default_sql = Some("'Active'::\"public\".\"Status\"".into());

        let joined = sql_of(&diff_schema_ops(&after, &schema_to_db_state(&before)).unwrap());
        let drop_default = at(
            &joined,
            "ALTER TABLE \"public\".\"Entry\" ALTER COLUMN \"status\" DROP DEFAULT;",
        );
        let set_default = at(
            &joined,
            "ALTER TABLE \"public\".\"Entry\" ALTER COLUMN \"status\" \
             SET DEFAULT 'Active'::\"public\".\"Status\";",
        );
        let convert = at(&joined, "ALTER COLUMN \"status\" TYPE \"public\".\"Status\" USING");
        assert!(
            drop_default < convert && convert < set_default,
            "the default has to come back after the conversion; got:\n{joined}"
        );
    }

    #[test]
    fn test_enum_rebuild_takes_down_and_recreates_a_dependent_interface_view() {
        // "cannot alter type of a column used by a view or rule" — an
        // interface view selects the column straight out of the implementor's
        // table, so the rebuild cannot start until the view is gone, and must
        // not leave the interface without a relation afterward.
        let build = |members: &[&str]| {
            let mut account = simple_type("default", "Account", "Account");
            account.abstract_ = true;
            account.materialized = true;
            account.properties = vec![prop("id", "uuid", false), prop("status", "\"public\".\"Status\"", true)];

            let mut individual = simple_type("default", "Individual", "Individual");
            individual.interfaces = vec!["default::Account".into()];
            individual.properties = vec![prop("id", "uuid", false), prop("status", "\"public\".\"Status\"", true)];

            SchemaDescriptor {
                types: vec![account, individual],
                enums: vec![EnumDescriptor {
                    name: "Status".into(),
                    module: "default".into(),
                    members: members.iter().map(|m| m.to_string()).collect(),
                }],
                ..Default::default()
            }
        };
        let before = build(&["Active", "Inactive", "Gone"]);
        let after = build(&["Active", "Inactive"]);

        // The view's SELECT text never mentions column types, so its hash is
        // unchanged by this migration — the case Phase 10 would otherwise skip.
        let state = schema_to_db_state(&before);
        assert!(
            state.views.iter().any(|v| v.name == "Account"),
            "fixture should have produced the interface view"
        );

        let joined = sql_of(&diff_schema_ops(&after, &state).unwrap());
        let drop_view = at(&joined, "DROP VIEW IF EXISTS \"public\".\"Account\";");
        let convert = at(&joined, "ALTER COLUMN \"status\" TYPE \"public\".\"Status\" USING");
        let recreate = at(&joined, "CREATE VIEW \"public\".\"Account\"");
        assert!(
            drop_view < convert && convert < recreate,
            "the view must come down before the conversion and go back after; got:\n{joined}"
        );
    }

    #[test]
    fn test_enum_rebuild_drops_and_recreates_a_function_taking_the_enum() {
        // A function with the enum in its signature carries a catalog
        // dependency and blocks DROP TYPE. Phases 3.5/11 only re-emit a
        // function whose DDL hash changed — which a rebuild does not change —
        // so without `torn_down_functions` this dropped it for good.
        use crate::schema::{FunctionDescriptor, FunctionParamDescriptor};

        let build = |members: &[&str]| {
            let mut s = enum_schema(members, "\"public\".\"Status\"");
            s.functions = vec![FunctionDescriptor {
                name: "label".into(),
                module: "default".into(),
                params: vec![FunctionParamDescriptor {
                    name: "s".into(),
                    pg_type: "\"public\".\"Status\"".into(),
                }],
                return_pg_type: "text".into(),
                return_is_object: false,
                return_is_set: false,
                return_is_polymorphic: false,
                volatility: "immutable".into(),
                body: "<str>s".into(),
            }];
            s
        };
        let before = build(&["Active", "Inactive", "Gone"]);
        let after = build(&["Active", "Inactive"]);

        let state = schema_to_db_state(&before);
        assert!(
            state.functions.iter().any(|f| f.name == "label"),
            "fixture should have produced the function"
        );

        let joined = sql_of(&diff_schema_ops(&after, &state).unwrap());
        // Dropped by catalog lookup, not by a reconstructed signature: a
        // body reading a session global changes the parameter list, and
        // overloads would each need their own statement.
        let drop_fns = at(
            &joined,
            "WHERE d.refobjid = '\"public\".\"Status__pylon_old\"'::regtype",
        );
        let drop_old = at(&joined, "DROP TYPE \"public\".\"Status__pylon_old\";");
        let recreate = at(&joined, "FUNCTION \"public\".\"label\"");
        assert!(
            drop_fns < drop_old && drop_old < recreate,
            "the function must go before the type and come back after; got:\n{joined}"
        );
    }

    #[test]
    fn test_enum_rebuild_forces_a_composite_rebuild_and_defers_the_old_type_drop() {
        // A composite holding the enum spells the attribute with the enum's
        // own name, which is identical on both sides of a rebuild — so
        // `composite_changed` sees nothing, yet the attribute still points at
        // the type about to be dropped ("column a of composite type … depends
        // on type …"). The drop has to wait for Phase 3.6.
        use crate::schema::{NamedTupleDescriptor, TupleMemberDescriptor, TupleMemberKind};

        let build = |members: &[&str]| {
            let mut holder = simple_type("default", "Entry", "Entry");
            holder.properties = vec![prop("id", "uuid", false), prop("pair", "__nt__:default::Pair", true)];
            holder.properties[1].tuple_members = Some(vec![TupleMemberDescriptor {
                name: Some("status".into()),
                kind: TupleMemberKind::Enum {
                    module: "default".into(),
                    name: "Status".into(),
                },
            }]);
            SchemaDescriptor {
                types: vec![holder],
                enums: vec![EnumDescriptor {
                    name: "Status".into(),
                    module: "default".into(),
                    members: members.iter().map(|m| m.to_string()).collect(),
                }],
                named_tuples: vec![NamedTupleDescriptor {
                    name: "Pair".into(),
                    module: "default".into(),
                    members: vec![TupleMemberDescriptor {
                        name: Some("status".into()),
                        kind: TupleMemberKind::Enum {
                            module: "default".into(),
                            name: "Status".into(),
                        },
                    }],
                }],
                ..Default::default()
            }
        };
        let before = build(&["Active", "Inactive", "Gone"]);
        let after = build(&["Active", "Inactive"]);

        let state = schema_to_db_state(&before);
        assert!(
            state.composites.iter().any(|c| c.name.starts_with("Pair")),
            "fixture should have produced the composite; got: {:?}",
            state.composites
        );

        let joined = sql_of(&diff_schema_ops(&after, &state).unwrap());
        let create_new = at(
            &joined,
            "CREATE TYPE \"public\".\"Status\" AS ENUM ('Active', 'Inactive');",
        );
        let composite_rebuild = at(&joined, "__new\" AS (");
        let drop_old = at(&joined, "DROP TYPE \"public\".\"Status__pylon_old\";");
        assert!(
            create_new < composite_rebuild && composite_rebuild < drop_old,
            "the composite must be rebuilt before the old enum is dropped; got:\n{joined}"
        );
    }

    // ── Moving types between modules ────────────────────────────────────────

    /// `Parent` (an enum property, a multi-link to `Child`, an audit trigger)
    /// and `Child`, all in `module`, plus a `logging::Audit` the trigger
    /// writes the type's name into.
    fn family_in(module: &str) -> SchemaDescriptor {
        family(module, "Parent", "Status")
    }

    /// `family_in`, with the parent type and its enum named `parent` and
    /// `status`. The parent's `name` carries a check constraint, whose name
    /// hashes the table it is on.
    fn family(module: &str, parent_name: &str, status: &str) -> SchemaDescriptor {
        use crate::schema::MultiLinkDescriptor;
        let mut child = simple_type(module, "Child", "Child");
        child.properties.push(prop("rank", "int4", true));
        let mut parent = simple_type(module, parent_name, parent_name);
        parent.properties[1].check_constraints = vec!["char_length(\"name\") <= 9".into()];
        parent
            .properties
            .push(prop("status", &format!("\"{module}\".\"{status}\""), true));
        parent.multilinks = vec![MultiLinkDescriptor {
            name: "children".into(),
            target: format!("{module}::Child"),
            through: None,
            nullable: true,
            description: None,
            default_pyql: None,
            on_delete: vec![],
            is_exclusive: false,
        }];
        parent.triggers = vec![crate::schema::TriggerDescriptor {
            on: 1,
            timing: "After".into(),
            handler: "insert logging::Audit { kind := __new__.__type__ }".into(),
        }];
        let mut audit = simple_type("logging", "Audit", "Audit");
        audit.properties.push(prop("kind", "text", true));
        SchemaDescriptor {
            types: vec![child, parent, audit],
            enums: vec![EnumDescriptor {
                name: status.into(),
                module: module.into(),
                members: vec!["Draft".into(), "Live".into()],
            }],
            ..Default::default()
        }
    }

    fn renames_of(target: &SchemaDescriptor, state: &DbState, previous: &SchemaDescriptor) -> Vec<Rename> {
        detect_unambiguous_renames(target, state, Some(previous))
            .into_iter()
            .map(|c| (c.old_module, c.old_table, c.new_module, c.new_table))
            .collect()
    }

    /// `family_in("a")` moved to `b` with `Parent` renamed `Holder` and its
    /// enum `Status` renamed `Phase`.
    fn renamed_family() -> (DbState, Vec<Rename>, String) {
        let before = family_in("a");
        let state = schema_to_db_state(&before);
        let target = family("b", "Holder", "Phase");
        let renames = renames_of(&target, &state, &before);
        let joined = sql_of(&diff_schema_ops_with_renames_and_fills(&target, &state, &renames, &[], &[]).unwrap());
        (state, renames, joined)
    }

    #[test]
    fn a_type_moved_under_a_new_name_is_renamed_not_dropped() {
        let (_, renames, joined) = renamed_family();
        let mut found = renames.clone();
        found.sort();
        assert_eq!(
            found,
            [
                (
                    "a".to_string(),
                    "Child".to_string(),
                    "b".to_string(),
                    "Child".to_string()
                ),
                (
                    "a".to_string(),
                    "Parent".to_string(),
                    "b".to_string(),
                    "Holder".to_string()
                ),
            ]
        );
        for statement in [
            r#"ALTER TABLE "a"."Parent" SET SCHEMA "b";"#,
            r#"ALTER TABLE "b"."Parent" RENAME TO "Holder";"#,
            r#"ALTER TABLE "a"."Parent.children" SET SCHEMA "b";"#,
            r#"ALTER TABLE "b"."Parent.children" RENAME TO "Holder.children";"#,
            r#"UPDATE "logging"."Audit" SET "kind" = 'b::Holder' WHERE "kind" = 'a::Parent';"#,
        ] {
            assert!(joined.contains(statement), "missing {statement}:\n{joined}");
        }
        assert!(!joined.contains("DROP TABLE"), "got:\n{joined}");
        assert!(!joined.contains("CREATE TABLE"), "got:\n{joined}");
    }

    #[test]
    fn an_enum_moved_under_a_new_name_with_the_same_labels_is_renamed() {
        let (_, _, joined) = renamed_family();
        let rename = at(&joined, r#"ALTER TYPE "a"."Status" RENAME TO "Phase";"#);
        let moved = at(&joined, r#"ALTER TYPE "a"."Phase" SET SCHEMA "b";"#);
        assert!(rename < moved, "renamed where it is, then moved:\n{joined}");
        assert!(!joined.contains("DROP TYPE"), "got:\n{joined}");
        assert!(!joined.contains("CREATE TYPE"), "got:\n{joined}");
        assert!(
            !joined.contains("ALTER COLUMN \"status\" TYPE"),
            "the column keeps its type:\n{joined}"
        );
    }

    #[test]
    fn an_enum_rename_is_offered_as_one() {
        let state = schema_to_db_state(&family_in("a"));
        let steps = diff_schema_steps(&family("a", "Parent", "Phase"), &state, &HashMap::new()).unwrap();
        assert!(
            steps
                .iter()
                .any(|s| s.prompt == "did you rename scalar type 'a::Status' to 'a::Phase'?"),
            "got: {:?}",
            steps.iter().map(|s| &s.prompt).collect::<Vec<_>>()
        );
    }

    #[test]
    fn enums_sharing_their_labels_are_not_paired_by_guesswork() {
        let mut before = family_in("a");
        before.enums.push(EnumDescriptor {
            name: "Other".into(),
            module: "a".into(),
            members: vec!["Live".into(), "Draft".into()],
        });
        let state = schema_to_db_state(&before);
        let mut target = family("a", "Parent", "Phase");
        target.enums.push(EnumDescriptor {
            name: "Else".into(),
            module: "a".into(),
            members: vec!["Draft".into(), "Live".into()],
        });
        let joined = diff_schema(&target, &state).unwrap().join("\n");
        assert!(!joined.contains("RENAME TO"), "two enums had those labels:\n{joined}");
    }

    #[test]
    fn a_renamed_tables_constraints_and_indexes_take_its_new_name() {
        let (state, _, joined) = renamed_family();
        assert!(
            joined.contains("conrelid = '\"b\".\"Holder\"'::regclass AND left(conname, 6) = 'Parent'"),
            "got:\n{joined}"
        );
        assert!(
            joined.contains("conrelid = '\"b\".\"Holder.children\"'::regclass"),
            "got:\n{joined}"
        );
        // The check keeps its expression, so it is renamed rather than
        // dropped and added again.
        let old = state
            .tables
            .iter()
            .find(|t| t.name == "Parent")
            .and_then(|t| t.checks.first())
            .map(|c| c.constraint_name.clone())
            .expect("the parent carries a check");
        let carried = renamed_prefix(&old, "Parent", "Holder").unwrap();
        assert!(
            joined.contains(&format!("RENAME CONSTRAINT \"{carried}\" TO \"Holder_name_")),
            "got:\n{joined}"
        );
        assert!(!joined.contains("ADD CONSTRAINT \"Holder_name_"), "got:\n{joined}");
        assert!(!joined.contains("DROP CONSTRAINT"), "got:\n{joined}");
    }

    #[test]
    fn a_rename_is_only_taken_unasked_when_nothing_rivals_it() {
        // Two old types that both look exactly like the new one.
        let mut before = family_in("a");
        let mut twin = before.types.iter().find(|t| t.name == "Parent").unwrap().clone();
        twin.name = "Twin".into();
        twin.table = "Twin".into();
        before.types.push(twin);
        let state = schema_to_db_state(&before);
        let renames = renames_of(&family("b", "Holder", "Status"), &state, &before);
        assert!(renames.iter().all(|r| r.3 != "Holder"), "got: {renames:?}");
    }

    #[test]
    fn a_rename_detected_once_is_not_offered_again() {
        let before = family_in("a");
        let state = schema_to_db_state(&before);
        let target = family("b", "Holder", "Phase");
        let all = detect_type_renames(&target, &state, &Guidance::default());
        assert!(all.len() > 2, "every old/new pairing is a candidate at first: {all:?}");
        let confirmed = renames_of(&target, &state, &before);
        let after = db_state_with_renames(&state, &confirmed, &[]);
        let left = detect_type_renames(&target, &after, &Guidance::default());
        assert!(left.is_empty(), "nothing is left to pair: {left:?}");
    }

    type Rename = (String, String, String, String);

    fn moved_family() -> (DbState, SchemaDescriptor, Vec<Rename>, String) {
        let state = schema_to_db_state(&family_in("a"));
        let target = family_in("b");
        let moves: Vec<(String, String, String, String)> =
            detect_unambiguous_renames(&target, &state, Some(&family_in("a")))
                .into_iter()
                .map(|c| (c.old_module, c.old_table, c.new_module, c.new_table))
                .collect();
        let joined = sql_of(&diff_schema_ops_with_renames_and_fills(&target, &state, &moves, &[], &[]).unwrap());
        (state, target, moves, joined)
    }

    #[test]
    fn a_type_that_changed_module_is_detected_as_a_move() {
        let (_, _, moves, _) = moved_family();
        let mut moved: Vec<&str> = moves.iter().map(|m| m.1.as_str()).collect();
        moved.sort();
        assert_eq!(moved, ["Child", "Parent"], "got: {moves:?}");
        assert!(moves.iter().all(|m| m.0 == "a" && m.2 == "b" && m.1 == m.3));
    }

    #[test]
    fn a_moved_type_takes_its_rows_junction_table_and_enum_along() {
        let (_, _, _, joined) = moved_family();
        for statement in [
            r#"ALTER TABLE "a"."Parent" SET SCHEMA "b";"#,
            r#"ALTER TABLE "a"."Parent.children" SET SCHEMA "b";"#,
            r#"ALTER TABLE "a"."Child" SET SCHEMA "b";"#,
            r#"ALTER TYPE "a"."Status" SET SCHEMA "b";"#,
        ] {
            assert!(joined.contains(statement), "missing {statement}:\n{joined}");
        }
        assert!(!joined.contains("DROP TABLE"), "nothing may be dropped:\n{joined}");
        assert!(!joined.contains("DROP TYPE"), "nothing may be dropped:\n{joined}");
        assert!(!joined.contains("CREATE TABLE"), "nothing may be re-created:\n{joined}");
        let create_schema = at(&joined, r#"CREATE SCHEMA IF NOT EXISTS "b";"#);
        assert!(
            create_schema < at(&joined, "SET SCHEMA"),
            "the module has to exist before anything moves into it:\n{joined}"
        );
    }

    #[test]
    fn a_moved_types_triggers_are_rebuilt_next_to_it() {
        // `SET SCHEMA` carries the triggers along and leaves their functions
        // in the old module, still writing the old type name.
        let (state, target, moves, joined) = moved_family();
        let old = state
            .trigger_functions
            .iter()
            .find(|f| f.table == "Parent" && f.function_schema == "a" && f.trigger != "pylon_cache_invalidate")
            .expect("the audit trigger's function is recorded in the baseline");
        let drop_trigger = at(
            &joined,
            &format!("DROP TRIGGER IF EXISTS \"{}\" ON \"b\".\"Parent\";", old.trigger),
        );
        at(
            &joined,
            &format!("DROP FUNCTION IF EXISTS \"a\".\"{}\"();", old.function),
        );
        let new = expected_trigger_functions(&target, &HashMap::new())
            .into_iter()
            .find(|f| f.table == "Parent")
            .expect("target has the audit trigger");
        assert_eq!(new.function_schema, "b");
        let create = at(&joined, &format!("FUNCTION \"b\".\"{}\"()", new.function));
        // Under the same name the old trigger is in the way; under a new one
        // it is just swept up afterwards.
        if new.trigger == old.trigger {
            assert!(drop_trigger < create, "the stale trigger goes first:\n{joined}");
        }
        assert!(!moves.is_empty());
    }

    #[test]
    fn a_moved_trigger_keeping_its_name_is_dropped_before_it_is_re_added() {
        // A rewrite's trigger name hashes only its own expression, so it is
        // the same in either module — and there already is one by that name
        // on the moved table, running the function left behind.
        let with_rewrite = |module: &str| {
            let mut schema = family_in(module);
            let parent = schema.types.iter_mut().find(|t| t.name == "Parent").unwrap();
            parent.triggers.clear();
            let mut done = prop("done", "bool", true);
            done.rewrites = vec![crate::schema::RewriteEntry {
                on: 1,
                handler: "EXISTS (.name)".into(),
            }];
            parent.properties.push(done);
            schema
        };
        let state = schema_to_db_state(&with_rewrite("a"));
        let target = with_rewrite("b");
        let moves: Vec<(String, String, String, String)> =
            detect_unambiguous_renames(&target, &state, Some(&with_rewrite("a")))
                .into_iter()
                .map(|c| (c.old_module, c.old_table, c.new_module, c.new_table))
                .collect();
        let joined = sql_of(&diff_schema_ops_with_renames_and_fills(&target, &state, &moves, &[], &[]).unwrap());
        let rewrite = state
            .trigger_functions
            .iter()
            .find(|f| f.trigger.contains("_rw_"))
            .expect("the rewrite trigger is recorded");
        let drop = at(
            &joined,
            &format!("DROP TRIGGER IF EXISTS \"{}\" ON \"b\".\"Parent\";", rewrite.trigger),
        );
        at(
            &joined,
            &format!("DROP FUNCTION IF EXISTS \"a\".\"{}\"();", rewrite.function),
        );
        let create = at(&joined, &format!("FUNCTION \"b\".\"{}\"()", rewrite.function));
        assert!(drop < create, "got:\n{joined}");
    }

    #[test]
    fn a_moved_types_stored_names_follow_it() {
        let (_, _, _, joined) = moved_family();
        for statement in [
            r#"UPDATE "logging"."Audit" SET "kind" = 'b::Parent' WHERE "kind" = 'a::Parent';"#,
            r#"UPDATE _pylon."IndexOutbox" SET type_name = 'b::Parent' WHERE type_name = 'a::Parent';"#,
            r#"UPDATE _pylon."SignalOutbox" SET type_name = 'b::Child' WHERE type_name = 'a::Child';"#,
        ] {
            assert!(joined.contains(statement), "missing {statement}:\n{joined}");
        }
    }

    #[test]
    fn a_type_name_leaving_two_modules_is_not_guessed_at() {
        let mut before = family_in("a");
        before
            .types
            .extend(family_in("c").types.into_iter().filter(|t| t.name == "Child"));
        let state = schema_to_db_state(&before);
        let moves = detect_unambiguous_renames(&family_in("b"), &state, Some(&before));
        assert!(
            moves.iter().all(|m| m.old_table != "Child"),
            "two Child tables could have gone either way: {moves:?}"
        );
    }

    #[test]
    fn a_same_named_table_pylon_never_declared_is_not_taken_over() {
        let state = schema_to_db_state(&family_in("a"));
        assert!(detect_unambiguous_renames(&family_in("b"), &state, None).is_empty());
        let unrelated = family_in("c");
        assert!(detect_unambiguous_renames(&family_in("b"), &state, Some(&unrelated)).is_empty());
    }

    #[test]
    fn a_stale_trigger_function_is_dropped_where_it_lives() {
        // An interface-link trigger sits on the implementor's table while its
        // function lives in the referencing type's module; dropping it under
        // the table's module found nothing.
        let target = family_in("a");
        let mut state = schema_to_db_state(&target);
        let table = state.tables.iter_mut().find(|t| t.name == "Child").unwrap();
        table.triggers.push("_ifl_Other_owner_deadbeef".into());
        state.trigger_functions.push(DbTriggerFunction {
            schema: "a".into(),
            table: "Child".into(),
            trigger: "_ifl_Other_owner_deadbeef".into(),
            function_schema: "elsewhere".into(),
            function: "_ifl_Other_owner_deadbeef".into(),
        });
        let joined = diff_schema(&target, &state).unwrap().join("\n");
        assert!(
            joined.contains(r#"DROP FUNCTION IF EXISTS "elsewhere"."_ifl_Other_owner_deadbeef"();"#),
            "got:\n{joined}"
        );
        assert!(!joined.contains(r#""a"."_ifl_Other_owner_deadbeef""#), "got:\n{joined}");
    }

    #[test]
    fn only_generated_orphaned_trigger_functions_are_dropped() {
        let target = family_in("a");
        let mut state = schema_to_db_state(&target);
        state.orphaned_trigger_functions = vec![
            DbFunctionName {
                schema: "a".into(),
                name: "Parent_rw_ins_0123456789ab".into(),
            },
            DbFunctionName {
                schema: "a".into(),
                name: "_excl_Parent_name".into(),
            },
            DbFunctionName {
                schema: "a".into(),
                name: "hand_written_audit".into(),
            },
        ];
        let joined = diff_schema(&target, &state).unwrap().join("\n");
        assert!(joined.contains(r#"DROP FUNCTION IF EXISTS "a"."Parent_rw_ins_0123456789ab"();"#));
        assert!(joined.contains(r#"DROP FUNCTION IF EXISTS "a"."_excl_Parent_name"();"#));
        assert!(!joined.contains("hand_written_audit"), "got:\n{joined}");
    }

    #[test]
    fn a_trigger_function_baseline_is_derived_when_it_was_never_recorded() {
        let schema = family_in("a");
        let mut state = schema_to_db_state(&schema);
        let recorded = std::mem::take(&mut state.trigger_functions);
        fill_trigger_functions(&mut state, &schema);
        assert_eq!(state.trigger_functions, recorded);
    }

    #[test]
    fn a_constraint_name_postgres_cut_short_still_counts_as_generated() {
        let full = format!("{}_deadbeef_check", "T".repeat(50));
        assert_eq!(pg_identifier(&full).len(), 63);
        assert!(is_generated_check_name(pg_identifier(&full)));
        assert!(same_identifier(&full, pg_identifier(&full)));
        assert!(!is_generated_check_name("Person_hand_written_check"));
    }
}

#[cfg(test)]
mod tuple_type_tests {
    use super::*;
    use crate::schema::{
        NamedTupleDescriptor, PropertyDescriptor, SchemaDescriptor, TupleMemberDescriptor, TupleMemberKind,
        TypeDescriptor, tuple_type,
    };

    fn scalar_member(name: &str, pg_type: &str) -> TupleMemberDescriptor {
        TupleMemberDescriptor {
            name: Some(name.to_string()),
            kind: TupleMemberKind::Scalar {
                pg_type: pg_type.to_string(),
            },
        }
    }

    fn prop(name: &str, pg_type: &str, tuple_members: Option<Vec<TupleMemberDescriptor>>) -> PropertyDescriptor {
        PropertyDescriptor {
            name: name.into(),
            pg_type: pg_type.into(),
            nullable: true,
            default_sql: None,
            default_pyql: None,
            description: None,
            check_constraints: vec![],
            is_exclusive: false,
            is_pk: false,
            is_readonly: false,
            rewrites: vec![],
            tuple_members,
            column_type: None,
        }
    }

    fn type_with(module: &str, name: &str, properties: Vec<PropertyDescriptor>) -> TypeDescriptor {
        TypeDescriptor {
            name: name.into(),
            module: module.into(),
            table: name.into(),
            abstract_: false,
            materialized: false,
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

    /// A schema with one named tuple and one type holding it, as a property
    /// of the given `pg_type` (`__nt__:default::Point`, or that with `[]`).
    fn point_schema(members: Vec<TupleMemberDescriptor>, prop_pg_type: &str) -> SchemaDescriptor {
        let mut schema = SchemaDescriptor::default();
        schema.named_tuples.push(NamedTupleDescriptor {
            name: "Point".into(),
            module: "default".into(),
            members,
        });
        schema
            .types
            .push(type_with("default", "Pin", vec![prop("at", prop_pg_type, None)]));
        schema
    }

    #[test]
    fn a_new_tuple_type_is_created_before_the_table_holding_it() {
        let schema = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point");
        let joined = diff_schema(&schema, &DbState::default()).unwrap().join("\n");

        let type_pos = joined.find("CREATE TYPE \"public\".\"Point_t\"").expect(&joined);
        let table_pos = joined.find("\"public\".\"Pin\" (").expect(&joined);
        assert!(type_pos < table_pos, "got:\n{joined}");
        assert!(
            joined.contains("\"at\" \"public\".\"Point_t\""),
            "the column must be declared with the composite type, got:\n{joined}"
        );
    }

    #[test]
    fn a_jsonb_column_is_converted_rather_than_cast() {
        // The upgrade path for a database written before tuples had types.
        // No cast reaches a composite from jsonb, so a blind `::type` here
        // would fail at apply time.
        let schema = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point");
        let mut current = schema_to_db_state(&schema);
        for table in &mut current.tables {
            for col in &mut table.columns {
                if col.name == "at" {
                    col.pg_type = "jsonb".into();
                }
            }
        }
        // The type itself already exists; only the column is behind.
        let joined = diff_schema(&schema, &current).unwrap().join("\n");

        assert!(
            joined.contains(
                "ALTER TABLE \"public\".\"Pin\" ALTER COLUMN \"at\" TYPE \"public\".\"Point_t\" \
                 USING _pylon.populate_tuple(NULL::\"public\".\"Point_t\", to_jsonb(\"at\"))"
            ),
            "got:\n{joined}"
        );
    }

    #[test]
    fn a_jsonb_array_column_is_converted_element_wise() {
        let schema = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point[]");
        let mut current = schema_to_db_state(&schema);
        for table in &mut current.tables {
            for col in &mut table.columns {
                if col.name == "at" {
                    col.pg_type = "jsonb[]".into();
                }
            }
        }
        let joined = diff_schema(&schema, &current).unwrap().join("\n");

        assert!(
            joined.contains(
                "TYPE \"public\".\"Point_t\"[] USING \
                 _pylon.populate_tuples(NULL::\"public\".\"Point_t\", to_jsonb(\"at\"))"
            ),
            "got:\n{joined}"
        );
    }

    #[test]
    fn a_tuple_type_the_schema_no_longer_declares_is_dropped() {
        let before = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point");
        let mut after = SchemaDescriptor::default();
        after
            .types
            .push(type_with("default", "Pin", vec![prop("at", "text", None)]));

        let joined = diff_schema(&after, &schema_to_db_state(&before)).unwrap().join("\n");
        assert!(
            joined.contains("DROP TYPE IF EXISTS \"public\".\"Point_t\";"),
            "got:\n{joined}"
        );
    }

    #[test]
    fn an_unchanged_tuple_type_produces_no_ddl() {
        let schema = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point");
        let current = schema_to_db_state(&schema);
        let ops = diff_schema(&schema, &current).unwrap();
        assert!(!ops.iter().any(|o| o.contains("Point_t")), "got:\n{}", ops.join("\n"));
    }

    #[test]
    fn a_member_added_to_a_named_tuple_replaces_the_type_in_order() {
        // PostgreSQL can append an attribute, but not insert one — and a
        // tuple's members are read by position, so the type is replaced
        // rather than altered. The order is the whole point: the
        // replacement before the column, the column before the drop.
        let before = point_schema(vec![scalar_member("x", "int8")], "__nt__:default::Point");
        let after = point_schema(
            vec![scalar_member("x", "int8"), scalar_member("y", "numeric")],
            "__nt__:default::Point",
        );

        let joined = diff_schema(&after, &schema_to_db_state(&before)).unwrap().join("\n");
        let create = joined
            .find("CREATE TYPE \"public\".\"Point_t__new\" AS (\"x\" int8, \"y\" numeric)")
            .expect(&joined);
        let retype = joined
            .find("ALTER COLUMN \"at\" TYPE \"public\".\"Point_t__new\"")
            .expect(&joined);
        let drop = joined.find("DROP TYPE \"public\".\"Point_t\";").expect(&joined);
        let rename = joined
            .find("ALTER TYPE \"public\".\"Point_t__new\" RENAME TO \"Point_t\"")
            .expect(&joined);
        assert!(create < retype && retype < drop && drop < rename, "got:\n{joined}");
    }

    #[test]
    fn a_tuple_held_by_another_tuple_is_replaced_along_with_it() {
        // `Pin` holds a `Point`, so replacing `Point` strands `Pin`'s
        // attribute on a type that is about to be dropped.
        fn schema_with(point_members: Vec<TupleMemberDescriptor>) -> SchemaDescriptor {
            let mut schema = SchemaDescriptor::default();
            schema.named_tuples.push(NamedTupleDescriptor {
                name: "Point".into(),
                module: "default".into(),
                members: point_members,
            });
            schema.named_tuples.push(NamedTupleDescriptor {
                name: "Pin".into(),
                module: "default".into(),
                members: vec![TupleMemberDescriptor {
                    name: Some("at".into()),
                    kind: TupleMemberKind::NamedTuple {
                        module: "default".into(),
                        name: "Point".into(),
                    },
                }],
            });
            schema.types.push(type_with(
                "default",
                "Marker",
                vec![prop("pin", "__nt__:default::Pin", None)],
            ));
            schema
        }
        let before = schema_with(vec![scalar_member("x", "int8")]);
        let after = schema_with(vec![scalar_member("x", "int8"), scalar_member("y", "int8")]);

        let joined = diff_schema(&after, &schema_to_db_state(&before)).unwrap().join("\n");
        assert!(
            joined.contains("CREATE TYPE \"public\".\"Pin_t__new\" AS (\"at\" \"public\".\"Point_t__new\")"),
            "the holder's replacement must point at the held type's replacement, got:\n{joined}"
        );
        // The column holds `Pin`, and that is the one that moves.
        assert!(
            joined.contains("ALTER COLUMN \"pin\" TYPE \"public\".\"Pin_t__new\""),
            "got:\n{joined}"
        );
        let drop_pin = joined.find("DROP TYPE \"public\".\"Pin_t\";").expect(&joined);
        let drop_point = joined.find("DROP TYPE \"public\".\"Point_t\";").expect(&joined);
        assert!(
            drop_pin < drop_point,
            "the holder has to go before the type it holds, got:\n{joined}"
        );
    }

    #[test]
    fn a_structural_shape_change_is_a_new_type_and_not_a_replacement() {
        // A structural tuple is named for its content, so a changed shape is
        // a different type — created, moved to, and the old one dropped, with
        // no replacement dance at all.
        let before_members = vec![scalar_member("name", "text")];
        let after_members = vec![scalar_member("name", "text"), scalar_member("value", "numeric")];
        let mut before = SchemaDescriptor::default();
        before.types.push(type_with(
            "default",
            "Webhook",
            vec![prop("headers", "jsonb", Some(before_members.clone()))],
        ));
        let mut after = SchemaDescriptor::default();
        after.types.push(type_with(
            "default",
            "Webhook",
            vec![prop("headers", "jsonb", Some(after_members.clone()))],
        ));

        let joined = diff_schema(&after, &schema_to_db_state(&before)).unwrap().join("\n");
        let old_name = tuple_type::structural_name(&before_members);
        let new_name = tuple_type::structural_name(&after_members);
        assert!(
            joined.contains(&format!("CREATE TYPE \"public\".\"{new_name}\"")),
            "got:\n{joined}"
        );
        assert!(
            joined.contains(&format!("DROP TYPE IF EXISTS \"public\".\"{old_name}\";")),
            "got:\n{joined}"
        );
        assert!(!joined.contains("__new"), "no replacement needed, got:\n{joined}");
    }

    #[test]
    fn a_module_that_only_declares_a_named_tuple_gets_its_schema_created() {
        let mut schema = SchemaDescriptor::default();
        schema.named_tuples.push(NamedTupleDescriptor {
            name: "Point".into(),
            module: "geo".into(),
            members: vec![scalar_member("x", "int8")],
        });
        let joined = diff_schema(&schema, &DbState::default()).unwrap().join("\n");
        let schema_pos = joined.find("CREATE SCHEMA IF NOT EXISTS \"geo\"").expect(&joined);
        let type_pos = joined.find("CREATE TYPE \"geo\".\"Point_t\"").expect(&joined);
        assert!(schema_pos < type_pos, "got:\n{joined}");
    }
}

#[cfg(test)]
mod tuple_type_live_tests {
    //! The upgrade a database written before tuples had types goes through,
    //! executed rather than merely asserted: no cast reaches a composite
    //! type from jsonb, so a conversion that only *looks* right in a string
    //! comparison would fail at apply time.
    use super::*;
    use crate::schema::{NamedTupleDescriptor, PropertyDescriptor, TupleMemberDescriptor, TupleMemberKind};
    use pylon_pgcon::PgPool;

    fn test_dsn() -> String {
        std::env::var("PYLON_PGCON_TEST_DSN").expect("PYLON_PGCON_TEST_DSN must be set to run live-Postgres tests")
    }

    fn unique_name(prefix: &str) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        format!("{prefix}_{nanos}")
    }

    fn scalar_member(name: &str, pg_type: &str) -> TupleMemberDescriptor {
        TupleMemberDescriptor {
            name: Some(name.to_string()),
            kind: TupleMemberKind::Scalar {
                pg_type: pg_type.to_string(),
            },
        }
    }

    fn prop(name: &str, pg_type: &str) -> PropertyDescriptor {
        PropertyDescriptor {
            name: name.into(),
            pg_type: pg_type.into(),
            nullable: true,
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

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn the_generated_conversion_keeps_every_member_exact() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        // `_pylon.populate_tuple`/`populate_tuples` live in the internal
        // schema, which `migration apply` ensures before running anything.
        crate::migrate::ensure_internal_schema(&pool).await.unwrap();

        let table = unique_name("tuple_upgrade");
        let point = unique_name("Point");
        pool.batch_execute(&format!(
            "CREATE TABLE \"{table}\" (\"at\" jsonb, \"legs\" jsonb[]);
             INSERT INTO \"{table}\" VALUES (
                 '{{\"x\": 1, \"y\": 2.5000}}'::jsonb,
                 ARRAY['{{\"x\": 3, \"y\": 4.0000}}'::jsonb]
             );
             INSERT INTO \"{table}\" VALUES (NULL, NULL);"
        ))
        .await
        .unwrap();

        // What the schema now says those columns are.
        let mut target = SchemaDescriptor::default();
        target.named_tuples.push(NamedTupleDescriptor {
            name: point.clone(),
            module: "default".into(),
            members: vec![scalar_member("x", "int8"), scalar_member("y", "numeric")],
        });
        target.types.push(TypeDescriptor {
            name: table.clone(),
            module: "default".into(),
            table: table.clone(),
            abstract_: false,
            materialized: false,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![
                prop("at", &format!("__nt__:default::{point}")),
                prop("legs", &format!("__nt__:default::{point}[]")),
            ],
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
        });

        // The database as it was: the same tables, but the columns still
        // jsonb and the composite type not there at all.
        let mut current = schema_to_db_state(&target);
        current.composites.clear();
        for t in &mut current.tables {
            for col in &mut t.columns {
                col.pg_type = match col.name.as_str() {
                    "at" => "jsonb".into(),
                    "legs" => "jsonb[]".into(),
                    other => other.into(),
                };
            }
        }

        let ops = diff_schema(&target, &current).unwrap();
        for sql in &ops {
            pool.batch_execute(sql)
                .await
                .unwrap_or_else(|e| panic!("the diff emitted DDL that does not run: {e}\n{sql}"));
        }

        let rows = pool
            .query_typed(
                &format!(
                    "SELECT ((\"at\").\"y\"::text, (\"legs\")[1].\"y\"::text) AS result
                     FROM \"{table}\" WHERE \"at\" IS NOT NULL"
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        let [row] = rows.as_slice() else {
            panic!("expected exactly the one row that had a value, got {rows:?}")
        };
        let pylon_value::DecodedValue::Composite(fields) = row else {
            panic!("expected a row, got {row:?}")
        };
        assert_eq!(
            fields,
            &vec![
                pylon_value::DecodedValue::Str("2.5000".into()),
                pylon_value::DecodedValue::Str("4.0000".into()),
            ],
            "every digit a decimal member was written with has to survive the conversion"
        );

        pool.batch_execute(&format!("DROP TABLE \"{table}\"; DROP TYPE \"{point}_t\";"))
            .await
            .unwrap();
    }

    /// An array-of-tuples column holding `[]` must stay an empty array
    /// rather than becoming an absent one — `[]` is a value, and the two are
    /// told apart everywhere else.
    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn an_empty_array_of_tuples_converts_to_an_empty_array() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        crate::migrate::ensure_internal_schema(&pool).await.unwrap();

        let tuple = unique_name("Header");
        pool.batch_execute(&format!(
            "CREATE TYPE \"{tuple}_t\" AS (\"name\" text, \"value\" text);"
        ))
        .await
        .unwrap();

        let rows = pool
            .query_typed(
                &format!(
                    "SELECT (
                         COALESCE(cardinality(_pylon.populate_tuples(NULL::\"{tuple}_t\", '[]'::jsonb))::text, 'absent'),
                         COALESCE(cardinality(_pylon.populate_tuples(NULL::\"{tuple}_t\", NULL::jsonb))::text, 'absent'),
                         COALESCE(cardinality(_pylon.populate_tuples(NULL::\"{tuple}_t\", 'null'::jsonb))::text, 'absent'),
                         COALESCE(cardinality(_pylon.populate_tuples(
                             NULL::\"{tuple}_t\",
                             '[{{\"name\": \"a\", \"value\": \"1\"}}]'::jsonb))::text, 'absent')
                     ) AS result"
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        let [pylon_value::DecodedValue::Composite(fields)] = rows.as_slice() else {
            panic!("expected one row of four members, got {rows:?}")
        };
        assert_eq!(
            fields,
            &vec![
                pylon_value::DecodedValue::Str("0".into()),
                pylon_value::DecodedValue::Str("absent".into()),
                pylon_value::DecodedValue::Str("absent".into()),
                pylon_value::DecodedValue::Str("1".into()),
            ],
            "an empty array stays empty; only a genuinely absent value stays absent"
        );

        pool.batch_execute(&format!("DROP TYPE \"{tuple}_t\";")).await.unwrap();
    }

    /// A positional value fills a tuple's members in declaration order
    /// whatever they are named. Mapped to `"0"`, `"1"`, … regardless, a
    /// named tuple matched none of them and came out as `(,,)`, silently.
    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn a_positional_value_fills_a_named_tuple_in_member_order() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        crate::migrate::ensure_internal_schema(&pool).await.unwrap();

        let rgb = unique_name("Rgb");
        let pair = unique_name("Pair");
        let swatch = unique_name("Swatch");
        pool.batch_execute(&format!(
            "CREATE TYPE \"{rgb}_t\" AS (\"r\" int2, \"g\" int2, \"b\" int2);
             CREATE TYPE \"{pair}_t\" AS (\"0\" text, \"1\" int8);
             CREATE TYPE \"{swatch}_t\" AS (\"label\" text, \"main\" \"{rgb}_t\", \"accents\" \"{rgb}_t\"[]);"
        ))
        .await
        .unwrap();

        let rows = pool
            .query_typed(
                &format!(
                    "SELECT (
                         _pylon.populate_tuple(NULL::\"{rgb}_t\", '[0, 73, 214]')::text,
                         _pylon.populate_tuple(NULL::\"{rgb}_t\", '{{\"r\": 0, \"g\": 73, \"b\": 214}}')::text,
                         _pylon.populate_tuple(NULL::\"{pair}_t\", '[\"a\", 1]')::text,
                         _pylon.populate_tuple(
                             NULL::\"{swatch}_t\", '[\"x\", [1, 2, 3], [[4, 5, 6], {{\"r\": 7, \"g\": 8, \"b\": 9}}]]')::text,
                         _pylon.populate_tuples(NULL::\"{rgb}_t\", '[[1, 2, 3], [4, 5, 6]]')::text,
                         _pylon.populate_tuple(NULL::\"{rgb}_t\", NULL::jsonb) IS NOT DISTINCT FROM NULL
                     ) AS result"
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        let [pylon_value::DecodedValue::Composite(fields)] = rows.as_slice() else {
            panic!("expected one row, got {rows:?}")
        };
        let str = |s: &str| pylon_value::DecodedValue::Str(s.into());
        assert_eq!(
            fields,
            &vec![
                str("(0,73,214)"),
                str("(0,73,214)"),
                str("(a,1)"),
                str("(x,\"(1,2,3)\",\"{\"\"(4,5,6)\"\",\"\"(7,8,9)\"\"}\")"),
                str("{\"(1,2,3)\",\"(4,5,6)\"}"),
                pylon_value::DecodedValue::Bool(true),
            ],
        );

        // A missing or extra member has no position to be told apart by, so
        // it is refused rather than padded or dropped — at the top level and
        // inside a nested tuple alike.
        for src in ["[1, 2]", "[1, 2, 3, 4]"] {
            let err = pool
                .query_typed(
                    &format!("SELECT _pylon.populate_tuple(NULL::\"{rgb}_t\", '{src}')::text AS result"),
                    &[],
                    &pool.types(),
                )
                .await
                .expect_err(src);
            assert!(err.to_string().contains("elements in the tuple"), "{src}: {err}");
        }
        let err = pool
            .query_typed(
                &format!("SELECT _pylon.populate_tuple(NULL::\"{swatch}_t\", '[\"x\", [1, 2], []]')::text AS result"),
                &[],
                &pool.types(),
            )
            .await
            .expect_err("a nested tuple one member short");
        assert!(
            err.to_string().contains("expected 3 elements in the tuple, got 2"),
            "{err}"
        );

        pool.batch_execute(&format!(
            "DROP TYPE \"{swatch}_t\"; DROP TYPE \"{pair}_t\"; DROP TYPE \"{rgb}_t\";"
        ))
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod enum_rebuild_live_tests {
    //! The enum rebuild, executed rather than asserted. PostgreSQL has no
    //! `ALTER TYPE … DROP VALUE`, so this sequence is the only way to reach a
    //! shrunk or reordered enum — and every statement in it exists because
    //! the database refuses the next one without it. A string comparison
    //! cannot tell whether that ordering is actually right.
    use super::*;
    use crate::schema::{EnumDescriptor, PropertyDescriptor};
    use pylon_pgcon::PgPool;

    fn test_dsn() -> String {
        std::env::var("PYLON_PGCON_TEST_DSN").expect("PYLON_PGCON_TEST_DSN must be set to run live-Postgres tests")
    }

    fn unique_name(prefix: &str) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        format!("{prefix}_{nanos}")
    }

    fn prop(name: &str, pg_type: &str) -> PropertyDescriptor {
        PropertyDescriptor {
            name: name.into(),
            pg_type: pg_type.into(),
            nullable: true,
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

    /// A schema with one enum and one table holding it twice — once plainly,
    /// once as an array, since the two convert through different expressions.
    fn schema_with(table: &str, enum_name: &str, members: &[&str]) -> SchemaDescriptor {
        let enum_ref = format!("\"public\".\"{enum_name}\"");
        SchemaDescriptor {
            types: vec![TypeDescriptor {
                name: table.into(),
                module: "default".into(),
                table: table.into(),
                abstract_: false,
                materialized: false,
                description: None,
                parents: vec![],
                interfaces: vec![],
                bases: vec![],
                properties: vec![
                    prop("n", "int8"),
                    prop("one", &enum_ref),
                    prop("many", &format!("{enum_ref}[]")),
                ],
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
            enums: vec![EnumDescriptor {
                name: enum_name.into(),
                module: "default".into(),
                members: members.iter().map(|m| m.to_string()).collect(),
            }],
            ..Default::default()
        }
    }

    /// Create the "before" database by hand: the enum as it was, a table
    /// holding it, an index and a CHECK over the column, and a default.
    async fn setup(pool: &PgPool, table: &str, enum_name: &str, members: &[&str]) {
        let values = members.iter().map(|m| format!("'{m}'")).collect::<Vec<_>>().join(", ");
        pool.batch_execute(&format!(
            "CREATE TYPE \"{enum_name}\" AS ENUM ({values});
             CREATE TABLE \"{table}\" (
                 \"n\" int8,
                 \"one\" \"{enum_name}\" DEFAULT '{}',
                 \"many\" \"{enum_name}\"[]
             );
             CREATE INDEX \"{table}_one_idx\" ON \"{table}\" (\"one\");
             ALTER TABLE \"{table}\" ADD CONSTRAINT \"{table}_chk\" CHECK (\"n\" > 0);",
            members[0]
        ))
        .await
        .unwrap();
    }

    async fn teardown(pool: &PgPool, table: &str, enum_name: &str) {
        let _ = pool
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS \"{table}\" CASCADE;
                 DROP TYPE IF EXISTS \"{enum_name}\" CASCADE;
                 DROP TYPE IF EXISTS \"{enum_name}__pylon_old\" CASCADE;"
            ))
            .await;
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn the_generated_rebuild_runs_and_preserves_every_row() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let table = unique_name("enum_holder");
        let enum_name = unique_name("Status");
        teardown(&pool, &table, &enum_name).await;
        setup(&pool, &table, &enum_name, &["Active", "Inactive", "Gone"]).await;

        pool.batch_execute(&format!(
            "INSERT INTO \"{table}\" VALUES
                 (1, 'Active', ARRAY['Active','Inactive']::\"{enum_name}\"[]),
                 (2, 'Inactive', NULL),
                 (3, NULL, NULL);"
        ))
        .await
        .unwrap();

        // Drop 'Gone' (no row holds it) *and* reverse the surviving two, so
        // this covers both halves of what ADD VALUE cannot express.
        let before = schema_with(&table, &enum_name, &["Active", "Inactive", "Gone"]);
        let after = schema_with(&table, &enum_name, &["Inactive", "Active"]);
        let ops = diff_schema(&after, &schema_to_db_state(&before)).unwrap();
        for sql in &ops {
            pool.batch_execute(sql)
                .await
                .unwrap_or_else(|e| panic!("the diff emitted DDL that does not run: {e}\n{sql}"));
        }

        // Rows intact, including the array and the NULLs.
        let rows = pool
            .query_typed(
                &format!(
                    "SELECT (\"n\"::text, coalesce(\"one\"::text, '-'),
                             coalesce(array_to_string(\"many\", ','), '-')) AS result
                     FROM \"{table}\" ORDER BY \"n\""
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 3, "rows were lost: {rows:?}");
        let flat = format!("{rows:?}");
        for expected in ["Active", "Inactive", "Active,Inactive"] {
            assert!(flat.contains(expected), "expected {expected:?} in {flat}");
        }

        // Declared order is now the physical order — which is what `ORDER BY`
        // on an enum column sorts by.
        let order = pool
            .query_typed(
                &format!(
                    "SELECT (string_agg(e.enumlabel, ',' ORDER BY e.enumsortorder)) AS result
                     FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid
                     WHERE t.typname = '{enum_name}'"
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        assert!(
            format!("{order:?}").contains("Inactive,Active"),
            "declared order should be the physical order; got {order:?}"
        );

        // The index, the CHECK and the default all came through.
        let survived = pool
            .query_typed(
                &format!(
                    "SELECT (
                         (SELECT count(*)::text FROM pg_indexes
                          WHERE tablename = '{table}' AND indexname = '{table}_one_idx'),
                         (SELECT count(*)::text FROM pg_constraint
                          WHERE conrelid = '\"{table}\"'::regclass AND conname = '{table}_chk'),
                         (SELECT count(*)::text FROM pg_attrdef
                          WHERE adrelid = '\"{table}\"'::regclass)
                     ) AS result"
                ),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        let survived = format!("{survived:?}");
        assert!(
            survived.matches('1').count() >= 2,
            "the index and CHECK should survive the rebuild; got {survived}"
        );

        teardown(&pool, &table, &enum_name).await;
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn the_rebuild_also_applies_inside_one_transaction() {
        // `watch` runs the whole diff in a single transaction, so the rebuild
        // has to hold together there too. Not obvious: the neighbouring
        // `ALTER TYPE … ADD VALUE` path spent years unable to use a value in
        // the transaction that added it, and a type *created* in one has no
        // such restriction — which is the difference this leans on.
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let table = unique_name("enum_tx");
        let enum_name = unique_name("Status");
        teardown(&pool, &table, &enum_name).await;
        setup(&pool, &table, &enum_name, &["Active", "Inactive", "Gone"]).await;
        pool.batch_execute(&format!("INSERT INTO \"{table}\" VALUES (1, 'Active', NULL);"))
            .await
            .unwrap();

        let before = schema_with(&table, &enum_name, &["Active", "Inactive", "Gone"]);
        let after = schema_with(&table, &enum_name, &["Inactive", "Active"]);
        let ops = diff_schema(&after, &schema_to_db_state(&before)).unwrap();

        pool.batch_execute(&format!("BEGIN;\n{}\nCOMMIT;", ops.join("\n")))
            .await
            .unwrap_or_else(|e| panic!("the rebuild does not survive one transaction: {e}"));

        // The row came across, and a fresh insert takes the rebuilt default.
        pool.batch_execute(&format!("INSERT INTO \"{table}\" (\"n\") VALUES (2);"))
            .await
            .unwrap();
        let rows = pool
            .query_typed(
                &format!("SELECT (\"n\"::text, \"one\"::text) AS result FROM \"{table}\" ORDER BY \"n\""),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "got {rows:?}");
        assert!(format!("{rows:?}").contains("Active"), "got {rows:?}");

        teardown(&pool, &table, &enum_name).await;
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn a_row_holding_a_dropped_member_stops_the_migration() {
        // The mapping for a dropped member's rows is the one thing a schema
        // cannot state, so the default conversion must *fail* rather than
        // invent one — naming the value, so the error says what to do.
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let table = unique_name("enum_legacy");
        let enum_name = unique_name("Status");
        teardown(&pool, &table, &enum_name).await;
        setup(&pool, &table, &enum_name, &["Active", "Membership"]).await;

        pool.batch_execute(&format!("INSERT INTO \"{table}\" VALUES (1, 'Membership', NULL);"))
            .await
            .unwrap();

        let before = schema_with(&table, &enum_name, &["Active", "Membership"]);
        let after = schema_with(&table, &enum_name, &["Active", "Member"]);
        let ops = diff_schema(&after, &schema_to_db_state(&before)).unwrap();

        let mut failure = None;
        for sql in &ops {
            if let Err(e) = pool.batch_execute(sql).await {
                failure = Some(e.to_string());
                break;
            }
        }
        let failure = failure.expect("the migration should have refused the legacy row");
        assert!(
            failure.contains("Membership"),
            "the error must name the value that has nowhere to go; got: {failure}"
        );

        teardown(&pool, &table, &enum_name).await;
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn an_override_maps_the_dropped_members_rows() {
        // And with the mapping supplied — what `migration create` prompts for
        // — the same rebuild carries the legacy rows across.
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let table = unique_name("enum_mapped");
        let enum_name = unique_name("Status");
        teardown(&pool, &table, &enum_name).await;
        setup(&pool, &table, &enum_name, &["Active", "Membership"]).await;

        pool.batch_execute(&format!(
            "INSERT INTO \"{table}\" VALUES
                 (1, 'Membership', ARRAY['Membership','Active']::\"{enum_name}\"[]);"
        ))
        .await
        .unwrap();

        let before = schema_with(&table, &enum_name, &["Active", "Membership"]);
        let after = schema_with(&table, &enum_name, &["Active", "Member"]);
        let steps = diff_schema_steps(&after, &schema_to_db_state(&before), &HashMap::new()).unwrap();

        // One override per column: the scalar takes a CASE, the array takes
        // `array_replace` — a USING expression cannot contain a subquery, so
        // unnest/array_agg is not available there.
        let enum_ref = format!("\"public\".\"{enum_name}\"");
        let mut overrides: HashMap<String, String> = HashMap::new();
        for step in &steps {
            for input in &step.required_input {
                let expr = if input.placeholder.ends_with("many") {
                    format!("array_replace(\"many\"::text[], 'Membership', 'Member')::{enum_ref}[]")
                } else {
                    format!(
                        "(CASE WHEN \"one\"::text = 'Membership' THEN 'Member' \
                         ELSE \"one\"::text END)::{enum_ref}"
                    )
                };
                overrides.insert(input.placeholder.clone(), expr);
            }
        }
        assert_eq!(overrides.len(), 2, "both columns should be offered: {overrides:?}");

        for step in &steps {
            for op in step.resolved_ddl(&overrides) {
                pool.batch_execute(&op.sql)
                    .await
                    .unwrap_or_else(|e| panic!("the resolved DDL does not run: {e}\n{}", op.sql));
            }
        }

        let rows = pool
            .query_typed(
                &format!("SELECT (\"one\"::text, array_to_string(\"many\", ',')) AS result FROM \"{table}\""),
                &[],
                &pool.types(),
            )
            .await
            .unwrap();
        let flat = format!("{rows:?}");
        assert!(
            flat.contains("Member"),
            "the mapping should have been applied; got {flat}"
        );
        assert!(
            !flat.contains("Membership"),
            "no row should still read as the dropped member; got {flat}"
        );

        teardown(&pool, &table, &enum_name).await;
    }
}
