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

//! Native port of `pylon.search.meilisearch.MeilisearchWorker`/
//! `pylon.search.worker.OpenSearchWorker` — both are near-identical in the
//! Python source (same grouping, fetch, and document-body logic, differing
//! only in which HTTP client they call), so this is one generic
//! `SearchIndexWorker<C>` instead of two near-duplicate types.
//!
//! A batch is split by `ClaimedRow::operation` before anything else runs:
//! a delete can't go through the fetch path, because the object no longer
//! exists in Postgres and the fetch would simply return no row for it —
//! leaving its document in the search index indefinitely.

use std::collections::HashMap;

use pylon_core as core;
use pylon_pgcon::PgListener;
use pylon_value::DecodedValue;
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{Error, Result};
use crate::index_worker::{BatchProcessor, ClaimedRow};
use crate::search_clients::{MeilisearchClient, OpenSearchClient};

/// Adapts `MeilisearchClient`/`OpenSearchClient`'s slightly different
/// constructors into one shape `SearchIndexWorker` can drive generically.
pub trait SearchSink: Send + Sync {
    fn index_document(
        &self,
        index: &str,
        doc_id: &str,
        fields: &HashMap<String, String>,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
    fn delete_document(&self, index: &str, doc_id: &str) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl SearchSink for MeilisearchClient {
    async fn index_document(&self, index: &str, doc_id: &str, fields: &HashMap<String, String>) -> Result<()> {
        MeilisearchClient::index_document(self, index, doc_id, fields).await
    }
    async fn delete_document(&self, index: &str, doc_id: &str) -> Result<()> {
        MeilisearchClient::delete_document(self, index, doc_id).await
    }
}

impl SearchSink for OpenSearchClient {
    async fn index_document(&self, index: &str, doc_id: &str, fields: &HashMap<String, String>) -> Result<()> {
        OpenSearchClient::index_document(self, index, doc_id, fields).await
    }
    async fn delete_document(&self, index: &str, doc_id: &str) -> Result<()> {
        OpenSearchClient::delete_document(self, index, doc_id).await
    }
}

/// Mirrors `MeilisearchWorker`/`OpenSearchWorker._deferred_index_name`.
fn deferred_index_name(type_name: &str, index_name: Option<&str>) -> String {
    let (module, tname) = type_name.rsplit_once("::").unwrap_or(("default", type_name));
    let base = format!("{module}__{tname}").to_lowercase();
    match index_name {
        Some(name) => format!("{base}__{}", name.to_lowercase()),
        None => base,
    }
}

/// Mirrors `..._search_index_pointers`.
fn search_index_pointers(
    schema: &core::schema::SchemaDescriptor,
    type_name: &str,
    index_name: Option<&str>,
) -> Vec<String> {
    let Some(td) = schema
        .types
        .iter()
        .find(|t| format!("{}::{}", t.module, t.name) == type_name)
    else {
        return Vec::new();
    };
    let Some(si) = td.search_indexes.iter().find(|s| s.index_name.as_deref() == index_name) else {
        return Vec::new();
    };
    si.pointers.iter().map(|p| p.name.clone()).collect()
}

/// Mirrors the `pointer_names`/`\n`-split document-body logic shared by
/// both Python workers.
fn split_source_text(pointer_names: &[String], source_text: &str) -> HashMap<String, String> {
    if !pointer_names.is_empty() && source_text.contains('\n') {
        source_text
            .splitn(pointer_names.len(), '\n')
            .zip(pointer_names.iter())
            .map(|(part, name)| (name.clone(), part.to_string()))
            .collect()
    } else {
        HashMap::from([("text".to_string(), source_text.to_string())])
    }
}

fn format_uuid(bytes: &[u8; 16]) -> String {
    let hex = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

struct FetchedDoc {
    id: [u8; 16],
    source_text: String,
}

fn decode_fetched_doc(value: &DecodedValue) -> Result<FetchedDoc> {
    let DecodedValue::Object(fields) = value else {
        return Err(Error::Decode(
            "compile_search_index_fetch: expected a named-column row".into(),
        ));
    };
    let field = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    let id = match field("id") {
        Some(DecodedValue::Uuid(b)) => *b,
        _ => return Err(Error::Decode("compile_search_index_fetch: missing/invalid 'id'".into())),
    };
    let source_text = match field("source_text") {
        Some(DecodedValue::Str(s)) => s.clone(),
        Some(DecodedValue::Null) | None => String::new(),
        _ => {
            return Err(Error::Decode(
                "compile_search_index_fetch: invalid 'source_text'".into(),
            ));
        }
    };
    Ok(FetchedDoc { id, source_text })
}

pub struct SearchIndexWorker<C: SearchSink> {
    schema: core::schema::SchemaDescriptor,
    client: C,
    index_kind: &'static str,
    index_prefix: Option<String>,
    fetch_sql: AsyncMutex<HashMap<(String, Option<String>), String>>,
}

impl<C: SearchSink> SearchIndexWorker<C> {
    pub fn new(schema: core::schema::SchemaDescriptor, client: C, index_kind: &'static str) -> Self {
        Self {
            schema,
            client,
            index_kind,
            index_prefix: None,
            fetch_sql: AsyncMutex::new(HashMap::new()),
        }
    }

    /// The database's `search_index_prefix`, which every index name this
    /// worker writes to is put under.
    pub fn with_index_prefix(mut self, prefix: Option<String>) -> Self {
        self.index_prefix = prefix;
        self
    }

    /// Mirrors `_ensure_fetch_sql` — lazily compiled and cached per
    /// `(type_name, index_name)`; a compile failure is logged and *not*
    /// cached, so it's retried on the next batch (matches the Python
    /// version's own behavior: it only writes the dict entry inside the
    /// `try`, so an exception leaves the key absent).
    async fn ensure_fetch_sql(&self, type_name: &str, index_name: Option<&str>) -> Option<String> {
        let key = (type_name.to_string(), index_name.map(str::to_string));
        if let Some(sql) = self.fetch_sql.lock().await.get(&key) {
            return Some(sql.clone());
        }
        match core::export::compile_search_index_fetch(type_name, index_name, &self.schema) {
            Ok(sql) => {
                self.fetch_sql.lock().await.insert(key, sql.clone());
                Some(sql)
            }
            Err(_) => {
                eprintln!(
                    "{}IndexWorker: cannot compile fetch SQL for ({type_name}, {index_name:?})",
                    self.index_kind
                );
                None
            }
        }
    }
}

impl<C: SearchSink + 'static> BatchProcessor for SearchIndexWorker<C> {
    fn index_kind(&self) -> &'static str {
        self.index_kind
    }

    async fn process_batch(&self, listener: &PgListener, rows: &[ClaimedRow]) -> Result<()> {
        let mut groups: HashMap<(String, Option<String>), Vec<&ClaimedRow>> = HashMap::new();
        for r in rows {
            groups
                .entry((r.type_name.clone(), r.index_name.clone()))
                .or_default()
                .push(r);
        }

        for ((type_name, index_name), group_rows) in groups {
            let search_index = core::schema::search_engine_index_name(
                self.index_prefix.as_deref(),
                &deferred_index_name(&type_name, index_name.as_deref()),
            );

            // Deletes are handled first and separately: the object is gone
            // from Postgres, so the fetch below would return nothing for it
            // and the document would be left behind in the search index.
            let (deletes, upserts): (Vec<&ClaimedRow>, Vec<&ClaimedRow>) = group_rows
                .iter()
                .partition(|r| r.operation == crate::index_worker::Operation::Delete);
            for row in &deletes {
                self.client
                    .delete_document(&search_index, &format_uuid(&row.object_id))
                    .await?;
            }
            if upserts.is_empty() {
                continue;
            }

            let Some(fetch_sql) = self.ensure_fetch_sql(&type_name, index_name.as_deref()).await else {
                continue;
            };

            let ids: Vec<DecodedValue> = upserts.iter().map(|r| DecodedValue::Uuid(r.object_id)).collect();
            let raw_records = listener
                .query_typed_named(&fetch_sql, &[DecodedValue::Array(ids)], &listener.types())
                .await?;
            if raw_records.is_empty() {
                continue;
            }
            let records = raw_records.iter().map(decode_fetched_doc).collect::<Result<Vec<_>>>()?;

            let pointer_names = search_index_pointers(&self.schema, &type_name, index_name.as_deref());
            for record in &records {
                let doc_id = format_uuid(&record.id);
                let doc_body = split_source_text(&pointer_names, &record.source_text);
                self.client.index_document(&search_index, &doc_id, &doc_body).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::index_worker::Operation;

    #[derive(Default)]
    struct RecordingSink {
        deleted: Mutex<Vec<(String, String)>>,
    }

    impl SearchSink for RecordingSink {
        async fn index_document(&self, _index: &str, _doc_id: &str, _fields: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_document(&self, index: &str, doc_id: &str) -> Result<()> {
            self.deleted
                .lock()
                .unwrap()
                .push((index.to_string(), doc_id.to_string()));
            Ok(())
        }
    }

    fn delete_row(index_name: Option<&str>) -> ClaimedRow {
        ClaimedRow {
            id: [0; 16],
            object_id: [7; 16],
            type_name: "blog::Post".to_string(),
            index_name: index_name.map(str::to_string),
            operation: Operation::Delete,
        }
    }

    async fn deleted_from(prefix: Option<&str>, index_name: Option<&str>) -> String {
        let dsn =
            std::env::var("PYLON_PGCON_TEST_DSN").expect("PYLON_PGCON_TEST_DSN must be set to run live-Postgres tests");
        let listener = PgListener::connect(&dsn, |_| {}).await.unwrap();
        let worker = SearchIndexWorker::new(
            core::schema::SchemaDescriptor::default(),
            RecordingSink::default(),
            "test",
        )
        .with_index_prefix(prefix.map(str::to_string));
        worker
            .process_batch(&listener, &[delete_row(index_name)])
            .await
            .unwrap();
        let deleted = worker.client.deleted.lock().unwrap();
        assert_eq!(deleted.len(), 1);
        deleted[0].0.clone()
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn a_prefixed_database_writes_to_its_own_index() {
        assert_eq!(deleted_from(None, None).await, "blog__post");
        assert_eq!(
            deleted_from(Some("app_catalyst"), None).await,
            "app_catalyst__blog__post"
        );
        assert_eq!(
            deleted_from(Some("app_catalyst"), Some("Titles")).await,
            "app_catalyst__blog__post__titles"
        );
    }
}
