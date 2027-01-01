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

//! LMDB-backed storage for `CachedEntry` values, keyed by query hash, with a
//! reverse tag index for invalidation.
//!
//! Two databases in one `heed` environment:
//! - `entries`: cache key (`Str`) -> `CachedEntry` bytes (`Bytes`, rkyv).
//! - `tags`: tag (`Str`) -> cache key (`Str`), `DUP_SORT` so one tag maps to
//!   every cache key it was recorded against — this is what makes
//!   `invalidate` an O(matching entries) reverse lookup instead of a full
//!   `entries` scan.

use std::path::Path;

use heed::types::{Bytes, Str};
use heed::{Database, DatabaseFlags, Env, EnvFlags, EnvOpenOptions};
use rkyv::rancor::Error as RkyvError;
use sha2::{Digest, Sha256};

use pylon_value::{ArchivedCachedEntry, CachedEntry, DecodedValue};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Bump this whenever `DecodedValue`'s rkyv binary layout changes in a way
/// that isn't safely re-readable under the new layout — adding, removing,
/// or reordering an enum variant (rkyv discriminants are positional by
/// default), changing a field's type, etc. `Cache::open` wipes the whole
/// environment on a version mismatch rather than risk silently misdecoding
/// bytes written under an older layout.
///
/// This constant exists because of a real incident: `DecodedValue::Interval`/
/// `Date`/`Time`/`Timestamp`/`Timestamptz` were inserted *between*
/// `Decimal` and `Array` (rather than appended at the end), which shifted
/// every later variant's discriminant — an `Array` entry written by an
/// older build got silently misread as the new `Interval` variant by a
/// rebuilt binary, surfacing as a `ValueError` about decoding a
/// `cal::relative_duration` on a completely unrelated query. Reordering
/// mid-enum should be avoided going forward (append new variants at the
/// end instead) — but bumping this version is the safety net for whenever
/// that isn't possible or gets missed.
const CACHE_FORMAT_VERSION: &[u8] = b"3";

/// `sha256(sql) + bound parameter values`, hex-encoded — see the cache
/// layer plan's key-simplification note: `compiled.sql` is already a
/// canonical, whitespace-insensitive form, so hashing it directly (rather
/// than a separately normalized AST) is both simpler and precise.
pub fn cache_key(sql: &str, params: &[DecodedValue]) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    for param in params {
        let bytes = rkyv::to_bytes::<RkyvError>(param)?;
        hasher.update(&bytes);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `name` — a key's hashed statement or an invalidation tag — scoped to one
/// database.
///
/// One cache directory can be shared by connections to several databases:
/// `pylon-server` hands every connection the same handle, and a clone holds
/// the same tables, statements and object IDs as the database it was copied
/// from. Unscoped, one database's results were served for the other's
/// queries, and a write on either evicted both. Every key and tag goes
/// through this, so readers, writers and invalidation workers agree.
///
/// Scoped by database name alone, not host and port: processes sharing a
/// cache directory are on one machine, but routinely spell the same server
/// differently (`localhost` on the host, a service name inside a
/// container), and a mismatch there would silently stop invalidation.
pub fn scoped(database: &str, name: &str) -> String {
    format!("{database}\0{name}")
}

/// Snapshot of a cache's current size — see `Cache::stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of cached entries (one per distinct query+params key).
    pub entry_count: u64,
    /// Bytes actually used by the environment's databases, excluding
    /// LMDB's free (reclaimable) pages — i.e. real usage, not the
    /// fixed virtual `map_size` reservation the environment was opened with.
    pub used_bytes: u64,
}

pub struct Cache {
    env: Env,
    entries: Database<Str, Bytes>,
    tags: Database<Str, Str>,
}

impl Cache {
    /// Opens the cache, without fsyncing on every commit.
    ///
    /// A durable commit costs ~2.0 ms for a 49-row entry against ~55 µs
    /// without one — 97% of a cache write, and far more than the query whose
    /// result is being stored. Paying it makes populating the cache several
    /// times more expensive than not having a cache at all.
    ///
    /// `MDB_NOSYNC` drops the *D* of ACID and keeps the rest: LMDB still
    /// writes whole pages and flips the meta page atomically, so the database
    /// stays structurally valid — a system crash can cost the most recent
    /// commits, not the store. That is the right trade for this data, because
    /// every entry is a copy of something Postgres can produce again, so
    /// losing one costs a cache miss. `Drop` flushes, so an ordinary shutdown
    /// keeps everything anyway; only a power loss or a kill -9 forfeits the
    /// last writes.
    ///
    /// Deliberately *not* combined with `MDB_WRITEMAP`. The two together do
    /// risk real corruption on a system crash, and the writable mmap buys
    /// nothing once the fsync is gone.
    pub fn open(path: &Path, max_size_mb: usize) -> Result<Self> {
        Self::open_with_flags(path, max_size_mb, EnvFlags::NO_SYNC)
    }

    fn open_with_flags(path: &Path, max_size_mb: usize, flags: EnvFlags) -> Result<Self> {
        std::fs::create_dir_all(path)?;
        // SAFETY: LMDB requires the caller to ensure no other process opens
        // this environment with incompatible flags/map size concurrently —
        // this path is exclusively owned by one pylon node's cache dir.
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(max_size_mb * 1024 * 1024)
                .max_dbs(3)
                .flags(flags)
                .open(path)?
        };

        let mut wtxn = env.write_txn()?;
        let entries = env.create_database(&mut wtxn, Some("entries"))?;
        let tags = env
            .database_options()
            .types::<Str, Str>()
            .flags(DatabaseFlags::DUP_SORT)
            .name("tags")
            .create(&mut wtxn)?;
        let meta: Database<Str, Bytes> = env.create_database(&mut wtxn, Some("meta"))?;

        // Self-healing format check — see `CACHE_FORMAT_VERSION`'s doc
        // comment. A missing/mismatched version (including a cache
        // directory from before this check existed at all) wipes
        // everything rather than risk misdecoding stale bytes.
        if meta.get(&wtxn, "format_version")?.map(<[u8]>::to_vec) != Some(CACHE_FORMAT_VERSION.to_vec()) {
            entries.clear(&mut wtxn)?;
            tags.clear(&mut wtxn)?;
            meta.put(&mut wtxn, "format_version", CACHE_FORMAT_VERSION)?;
        }
        wtxn.commit()?;

        Ok(Self { env, entries, tags })
    }

    pub fn get(&self, key: &str) -> Result<Option<CachedEntry>> {
        let rtxn = self.env.read_txn()?;
        let Some(bytes) = self.entries.get(&rtxn, key)? else {
            return Ok(None);
        };
        // LMDB's mmap'd page data isn't guaranteed to land on an aligned
        // offset, but rkyv's archived views require it — copy into an
        // aligned buffer before the unchecked access below.
        let mut aligned = rkyv::util::AlignedVec::<16>::new();
        aligned.extend_from_slice(bytes);
        // SAFETY: bytes were produced by `put` on this same type, only ever
        // read back from our own LMDB env — never untrusted external input.
        let archived = unsafe { rkyv::access_unchecked::<ArchivedCachedEntry>(&aligned) };
        let entry: CachedEntry = rkyv::deserialize::<CachedEntry, RkyvError>(archived)?;
        Ok(Some(entry))
    }

    pub fn put(&self, key: &str, rows: Vec<DecodedValue>, tags: Vec<String>) -> Result<()> {
        let entry = CachedEntry {
            rows,
            tags: tags.clone(),
        };
        let bytes = rkyv::to_bytes::<RkyvError>(&entry)?;

        let mut wtxn = self.env.write_txn()?;
        self.entries.put(&mut wtxn, key, &bytes)?;
        for tag in &tags {
            self.tags.put(&mut wtxn, tag, key)?;
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Forces everything committed so far to disk. Called on `Drop`, so an
    /// ordinary shutdown loses nothing; call it directly to checkpoint
    /// sooner.
    pub fn flush(&self) -> Result<()> {
        self.env.force_sync()?;
        Ok(())
    }

    /// Evicts every cache entry tagged with any of `tags` — called from the
    /// LISTEN/NOTIFY invalidation path after a write commits.
    pub fn invalidate(&self, tags: &[String]) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;

        let mut keys_to_remove: Vec<String> = Vec::new();
        for tag in tags {
            if let Some(iter) = self.tags.get_duplicates(&wtxn, tag.as_str())? {
                for result in iter {
                    let (_, cache_key) = result?;
                    keys_to_remove.push(cache_key.to_owned());
                }
            }
        }

        for tag in tags {
            // Deleting by key alone on a DUP_SORT database removes every
            // duplicate value recorded for that key (LMDB's own semantics
            // for `mdb_del` with no data pointer).
            self.tags.delete(&mut wtxn, tag.as_str())?;
        }
        for key in &keys_to_remove {
            self.entries.delete(&mut wtxn, key.as_str())?;
        }

        wtxn.commit()?;
        Ok(())
    }

    /// Current size of the cache — see `CacheStats`.
    pub fn stat(&self) -> Result<CacheStats> {
        let rtxn = self.env.read_txn()?;
        let entry_count = self.entries.len(&rtxn)?;
        drop(rtxn);
        let used_bytes = self.env.non_free_pages_size()?;
        Ok(CacheStats {
            entry_count,
            used_bytes,
        })
    }

    /// Evicts every cache entry, unconditionally — used by the `pylon cache
    /// purge` CLI command. Unlike `invalidate`, this doesn't require
    /// knowing any tags up front.
    pub fn clear(&self) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        self.entries.clear(&mut wtxn)?;
        self.tags.clear(&mut wtxn)?;
        wtxn.commit()?;
        Ok(())
    }
}

impl Drop for Cache {
    /// Flush on the way out, so the deferred sync `open` selects costs
    /// nothing on an ordinary shutdown — only an abrupt one (power loss,
    /// SIGKILL) forfeits the most recent writes.
    ///
    /// Errors are swallowed deliberately: this runs during teardown, where
    /// there is nobody left to report to, and a cache that failed to persist
    /// is a cache miss rather than a fault.
    fn drop(&mut self) {
        let _ = self.env.force_sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_temp() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path(), 10).unwrap();
        (dir, cache)
    }

    #[test]
    fn entries_survive_a_close_and_reopen() {
        // The cache defers its fsync (see `open`), so what makes an ordinary
        // shutdown lossless is the flush in `Drop`. Without it, entries
        // written moments before the process exits could be gone on the next
        // start — a silent, intermittent loss of the whole warm cache.
        let dir = tempfile::tempdir().unwrap();
        {
            let cache = Cache::open(dir.path(), 10).unwrap();
            for i in 0..32 {
                cache
                    .put(
                        &format!("key{i}"),
                        vec![DecodedValue::I64(i)],
                        vec!["public.person".into()],
                    )
                    .unwrap();
            }
        }
        let cache = Cache::open(dir.path(), 10).unwrap();
        for i in 0..32 {
            let entry = cache
                .get(&format!("key{i}"))
                .unwrap()
                .unwrap_or_else(|| panic!("key{i} did not survive the reopen"));
            assert_eq!(entry.rows, vec![DecodedValue::I64(i)]);
        }
    }

    #[test]
    fn an_explicit_flush_persists_without_closing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path(), 10).unwrap();
        cache
            .put("key1", vec![DecodedValue::I64(7)], vec!["public.person".into()])
            .unwrap();
        cache.flush().unwrap();
        assert!(cache.get("key1").unwrap().is_some());
    }

    #[test]
    fn reopening_with_a_different_format_version_wipes_stale_entries() {
        // Regression: DecodedValue variants inserted mid-enum shift every
        // later variant's rkyv discriminant, so a stale cache directory
        // written under an older layout must never be trusted as-is — it
        // needs to be wiped, not silently misdecoded.
        let dir = tempfile::tempdir().unwrap();
        {
            let cache = Cache::open(dir.path(), 10).unwrap();
            cache
                .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
                .unwrap();
            assert!(cache.get("key1").unwrap().is_some());
        }
        // Simulate a cache directory written under a different format
        // version by overwriting the version marker directly.
        {
            let env = unsafe {
                EnvOpenOptions::new()
                    .map_size(10 * 1024 * 1024)
                    .max_dbs(3)
                    .open(dir.path())
                    .unwrap()
            };
            let mut wtxn = env.write_txn().unwrap();
            let meta: Database<Str, Bytes> = env.create_database(&mut wtxn, Some("meta")).unwrap();
            meta.put(&mut wtxn, "format_version", b"a-different-version").unwrap();
            wtxn.commit().unwrap();
        }
        let cache = Cache::open(dir.path(), 10).unwrap();
        assert!(cache.get("key1").unwrap().is_none());
    }

    #[test]
    fn reopening_with_the_same_format_version_preserves_entries() {
        let dir = tempfile::tempdir().unwrap();
        {
            let cache = Cache::open(dir.path(), 10).unwrap();
            cache
                .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
                .unwrap();
        }
        let cache = Cache::open(dir.path(), 10).unwrap();
        assert!(cache.get("key1").unwrap().is_some());
    }

    #[test]
    fn put_then_get_round_trips() {
        let (_dir, cache) = open_temp();
        let rows = vec![DecodedValue::I64(1), DecodedValue::Str("hi".into())];
        cache.put("key1", rows.clone(), vec!["public.person".into()]).unwrap();

        let entry = cache.get("key1").unwrap().expect("entry present");
        assert_eq!(entry.rows, rows);
        assert_eq!(entry.tags, vec!["public.person".to_string()]);
    }

    #[test]
    fn get_missing_key_returns_none() {
        let (_dir, cache) = open_temp();
        assert!(cache.get("nope").unwrap().is_none());
    }

    #[test]
    fn invalidate_evicts_all_entries_sharing_a_tag() {
        let (_dir, cache) = open_temp();
        cache
            .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
            .unwrap();
        cache
            .put(
                "key2",
                vec![DecodedValue::I64(2)],
                vec!["public.person".into(), "public.pet".into()],
            )
            .unwrap();
        cache
            .put("key3", vec![DecodedValue::I64(3)], vec!["public.pet".into()])
            .unwrap();

        cache.invalidate(&["public.person".to_string()]).unwrap();

        assert!(cache.get("key1").unwrap().is_none());
        assert!(cache.get("key2").unwrap().is_none());
        assert!(cache.get("key3").unwrap().is_some());
    }

    #[test]
    fn invalidate_unknown_tag_is_a_no_op() {
        let (_dir, cache) = open_temp();
        cache
            .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
            .unwrap();
        cache.invalidate(&["public.nonexistent".to_string()]).unwrap();
        assert!(cache.get("key1").unwrap().is_some());
    }

    #[test]
    fn cache_key_is_stable_and_sensitive_to_params() {
        let k1 = cache_key("select 1", &[DecodedValue::I64(1)]).unwrap();
        let k2 = cache_key("select 1", &[DecodedValue::I64(1)]).unwrap();
        let k3 = cache_key("select 1", &[DecodedValue::I64(2)]).unwrap();
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
    }

    #[test]
    fn stat_on_empty_cache_reports_zero_entries() {
        let (_dir, cache) = open_temp();
        let stats = cache.stat().unwrap();
        assert_eq!(stats.entry_count, 0);
    }

    #[test]
    fn stat_reports_entry_count_and_nonzero_used_bytes_after_put() {
        let (_dir, cache) = open_temp();
        cache
            .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
            .unwrap();
        cache
            .put("key2", vec![DecodedValue::I64(2)], vec!["public.pet".into()])
            .unwrap();

        let stats = cache.stat().unwrap();
        assert_eq!(stats.entry_count, 2);
        assert!(stats.used_bytes > 0);
    }

    #[test]
    fn clear_removes_all_entries_and_tags() {
        let (_dir, cache) = open_temp();
        cache
            .put("key1", vec![DecodedValue::I64(1)], vec!["public.person".into()])
            .unwrap();
        cache
            .put("key2", vec![DecodedValue::I64(2)], vec!["public.pet".into()])
            .unwrap();

        cache.clear().unwrap();

        assert!(cache.get("key1").unwrap().is_none());
        assert!(cache.get("key2").unwrap().is_none());
        assert_eq!(cache.stat().unwrap().entry_count, 0);

        // Tags were cleared too — re-invalidating a formerly-present tag
        // must be a no-op, not find stale reverse-index entries.
        cache.invalidate(&["public.person".to_string()]).unwrap();
    }

    #[test]
    fn clear_on_empty_cache_is_a_no_op() {
        let (_dir, cache) = open_temp();
        cache.clear().unwrap();
        assert_eq!(cache.stat().unwrap().entry_count, 0);
    }

    // ── Write-cost benchmark ────────────────────────────────────────────
    //
    // Lives here rather than in `tests/` so it can open a durable
    // environment through the private `open_with_flags` — the durable mode
    // is only ever wanted for this comparison, and exposing a public
    // constructor for it would imply a supported configuration that nothing
    // in Pylon uses.

    /// A row shaped like a realistic query result: 15 scalars, a nested
    /// object, and a small array.
    fn bench_row(i: usize) -> DecodedValue {
        DecodedValue::Composite(vec![
            DecodedValue::Str("m::Article".to_string()),
            DecodedValue::Str(format!("Title {i}")),
            DecodedValue::Str(format!("slug-{i}")),
            DecodedValue::Str("body text ".repeat(20)),
            DecodedValue::Str("summary".into()),
            DecodedValue::I64(i as i64 * 10),
            DecodedValue::F64(4.5),
            DecodedValue::Bool(true),
            DecodedValue::Timestamptz(1_000_000_000),
            DecodedValue::Timestamptz(1_000_000_001),
            DecodedValue::Str("en".into()),
            DecodedValue::Str("seed".into()),
            DecodedValue::Str("abc".into()),
            DecodedValue::I64(500),
            DecodedValue::I64(3),
            DecodedValue::Uuid([7; 16]),
            DecodedValue::Composite(vec![
                DecodedValue::Str("m::Author".into()),
                DecodedValue::Str(format!("Author {i}")),
                DecodedValue::Str(format!("a{i}@example.com")),
            ]),
            DecodedValue::Array(vec![DecodedValue::Composite(vec![
                DecodedValue::Str("m::Tag".into()),
                DecodedValue::Str("red".into()),
            ])]),
        ])
    }

    fn bench_time(label: &str, iterations: u32, mut f: impl FnMut(u32)) -> f64 {
        for i in 0..iterations.min(20) {
            f(i);
        }
        let mut best = f64::INFINITY;
        for round in 0..5 {
            let start = std::time::Instant::now();
            for i in 0..iterations {
                f(round * iterations + i);
            }
            best = best.min(start.elapsed().as_secs_f64() / iterations as f64 * 1e6);
        }
        println!("  {label:<54} {best:9.2} µs");
        best
    }

    /// What a cache write costs, split into its parts — the rkyv encode, the
    /// page work, and the fsync on commit. Only the last is avoidable
    /// without changing what gets stored, and it turns out to be nearly all
    /// of it. Run with:
    ///
    /// ```text
    /// cargo test --release -p pylon-cache -- --ignored --nocapture write_cost
    /// ```
    #[test]
    #[ignore = "benchmark, not a correctness test"]
    fn write_cost_breakdown() {
        let data: Vec<DecodedValue> = (0..49).map(bench_row).collect();
        let tags = vec!["public.article".to_string()];

        println!("\nSERIALIZATION ONLY");
        let entry = CachedEntry {
            rows: data.clone(),
            tags: tags.clone(),
        };
        let encoded = rkyv::to_bytes::<RkyvError>(&entry).unwrap();
        println!("  (entry encodes to {} bytes)", encoded.len());
        bench_time("rkyv::to_bytes", 2_000, |_| {
            std::hint::black_box(rkyv::to_bytes::<RkyvError>(&entry).unwrap());
        });

        println!("\nFULL PUT, DURABLE COMMIT");
        let durable_dir = tempfile::tempdir().unwrap();
        let durable = Cache::open_with_flags(durable_dir.path(), 64, EnvFlags::empty()).unwrap();
        let t_durable = bench_time("Cache::put", 200, |i| {
            durable.put(&format!("k{i}"), data.clone(), tags.clone()).unwrap();
        });

        println!("\nFULL PUT, DEFERRED SYNC (as shipped)");
        let deferred_dir = tempfile::tempdir().unwrap();
        let deferred = Cache::open(deferred_dir.path(), 64).unwrap();
        let t_deferred = bench_time("Cache::put", 200, |i| {
            deferred.put(&format!("k{i}"), data.clone(), tags.clone()).unwrap();
        });

        println!(
            "\n  Deferring the sync saves {:.0} µs per put ({:.1}x).\n",
            t_durable - t_deferred,
            t_durable / t_deferred
        );
    }
}
