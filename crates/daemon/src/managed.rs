use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ai_file_search_indexer::{
    BinaryIndex, FileIndexStore, FileIndexWriter, IndexWriterGuard, MemoryIndexStore,
    RefreshSummary, ScanOptions,
};
use ai_file_search_protocol::{Request, Response};
use serde_json::json;
use tokio::time::{Instant, sleep_until};

use super::{publish_comparison, scan_and_compare, scan_index, scheduler::Scheduler, search};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const PREFIX_RECORDS: usize = 1024;
const PREFIX_PATH_BYTES: usize = 256 * 1024;
const QUERY_IDLE: Duration = Duration::from_secs(15);

pub(super) struct AutoScope {
    pub root: PathBuf,
    pub policy: ScanOptions,
}

impl AutoScope {
    fn refresh(
        &self,
        guard: &mut IndexWriterGuard,
        artifacts: &[PathBuf],
    ) -> Result<(usize, RefreshSummary), String> {
        let index = guard.index_path().to_owned();
        let mut store = FileIndexWriter::open(guard).map_err(|_| "index open failed")?;
        let root = store
            .root_path()
            .filter(|path| path.is_absolute())
            .ok_or("index root missing or relative")?;
        if store.scan_policy() != Some(&self.policy) {
            return Err("index scan policy changed".into());
        }
        if fs::canonicalize(root).map_err(|_| "index root unavailable")? != self.root {
            return Err("index root changed".into());
        }
        let comparison = scan_and_compare(
            &store,
            &index,
            &serde_json::Value::Null,
            None,
            artifacts,
            scan_index,
        )
        .map_err(|_| "scan failed")?;
        publish_comparison(&mut store, comparison, true, FileIndexWriter::save)
            .map_err(|_| "index save failed".into())
    }
}

pub(super) struct ManagedSession {
    pub scheduler: Scheduler,
    pub cache: QueryCache,
    scope: Option<AutoScope>,
}

impl ManagedSession {
    pub fn new(seconds: Option<u64>, scope: Option<AutoScope>) -> Self {
        debug_assert_eq!(seconds.is_some(), scope.is_some());
        Self {
            scheduler: Scheduler::new(seconds),
            cache: QueryCache::default(),
            scope,
        }
    }

    pub async fn next_connection<T>(
        &mut self,
        guard: &mut IndexWriterGuard,
        artifacts: &[PathBuf],
        connection: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        // Preserve the pending pipe/accept future across timer and eviction wakes.
        tokio::pin!(connection);
        loop {
            tokio::select! {
                biased;
                () = self.scheduler.wait_due() => {
                    self.cache.clear();
                    let scope = self.scope.as_ref().expect("enabled timer has validated scope");
                    self.scheduler.record(scope.refresh(guard, artifacts));
                }
                () = self.cache.wait_expiry() => self.cache.clear(),
                accepted = &mut connection => return accepted,
            }
        }
    }
}

// The managed writer owns all supported publications. Also notice ordinary
// out-of-band changes between queries without reopening the whole snapshot.
#[derive(PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    unix_id: (u64, u64, i64, i64),
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            unix_id: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }
}

// A missing three-byte window proves absence. Fold each byte to seven bits:
// ASCII triples have distinct slots; collisions only cause extra full reads.
struct NameWindows(Box<[u64]>);

impl NameWindows {
    fn slots(value: &[u8]) -> impl Iterator<Item = (usize, u64)> + '_ {
        value.windows(3).map(|triple| {
            let byte = |i: usize| usize::from(triple[i].to_ascii_lowercase() & 127);
            let slot = (byte(0) << 14) | (byte(1) << 7) | byte(2);
            (slot >> 6, 1 << (slot & 63))
        })
    }

    fn build(store: &FileIndexStore) -> Self {
        let mut bits = vec![0; 1 << (21 - 6)].into_boxed_slice();
        for file in store.iter_files() {
            let mut name = file.file_name();
            let folded;
            if !name.is_ascii() {
                folded = name.to_lowercase();
                name = &folded;
            }
            for (word, mask) in Self::slots(name.as_bytes()) {
                bits[word] |= mask;
            }
        }
        Self(bits)
    }

    fn may_contain(&self, query: &str) -> bool {
        Self::slots(query.to_lowercase().as_bytes()).all(|(word, mask)| self.0[word] & mask != 0)
    }
}

enum Snapshot {
    Binary(BinaryIndex),
    Full {
        store: FileIndexStore,
        total: Option<u64>,
    },
    Prefix {
        files: MemoryIndexStore,
        windows: NameWindows,
        count: usize,
        total: u64,
    },
}

impl Snapshot {
    fn open(path: &Path) -> io::Result<Self> {
        match BinaryIndex::open(path)? {
            Some(index) => Ok(Self::Binary(index)),
            None => Ok(Self::Full {
                store: FileIndexStore::open(path)?,
                total: None,
            }),
        }
    }

    fn compact(self, budget: usize) -> Self {
        let Self::Full { store, total } = self else {
            return self;
        };
        if store.estimated_heap_bytes() <= budget {
            return Self::Full { store, total };
        }
        // A contiguous prefix proves top-k ordering only when it fills the limit.
        let mut files = MemoryIndexStore::new();
        let mut remaining = PREFIX_PATH_BYTES;
        for file in store.iter_files().take(PREFIX_RECORDS) {
            let len = file.relative_path.as_normalized().len();
            if len > remaining {
                break;
            }
            remaining -= len;
            files.upsert_file(file.clone());
        }
        Self::Prefix {
            files,
            windows: NameWindows::build(&store),
            count: store.file_count(),
            total: total.unwrap_or_else(|| store.total_size_bytes()),
        }
    }

    fn answer(&mut self, request: &Request, query: Option<&str>) -> Option<Response> {
        let (count, total) = match self {
            Self::Binary(index) => {
                if let Some(query) = query {
                    return match index.search(query, super::search_limit(request)) {
                        Ok(files) => search(files.iter(), request, true),
                        Err(error) => Some(Response::error(
                            request.id,
                            format!("index read failed: {error}"),
                        )),
                    };
                }
                (index.file_count(), index.total_size_bytes())
            }
            Self::Full { store, total } => {
                if let Some(query) = query {
                    return search(store.matching_files(query), request, true);
                }
                (
                    store.file_count(),
                    *total.get_or_insert_with(|| store.total_size_bytes()),
                )
            }
            Self::Prefix {
                files,
                windows,
                count,
                total,
            } => {
                if let Some(query) = query {
                    if !windows.may_contain(query) {
                        return search(std::iter::empty(), request, true);
                    }
                    return search(files.matching_files(query), request, false);
                }
                (*count, *total)
            }
        };
        Some(Response::success(
            request.id,
            json!({"files": count, "total_bytes":total}),
        ))
    }
}

struct CachedSnapshot {
    snapshot: Snapshot,
    stamp: Stamp,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct QueryCache(Option<CachedSnapshot>);

impl QueryCache {
    pub fn clear(&mut self) {
        self.0 = None;
    }

    async fn wait_expiry(&self) {
        match &self.0 {
            None => std::future::pending().await,
            Some(entry) if Instant::now() >= entry.expires => {}
            Some(entry) => sleep_until(entry.expires).await,
        }
    }

    pub fn answer(path: &Path, request: &Request, cache: Option<&mut Self>) -> Response {
        let query = if request.method == "search" {
            let Some(query) = request
                .params
                .get("query")
                .and_then(serde_json::Value::as_str)
            else {
                return Response::error(request.id, "missing string param: query");
            };
            Some(query)
        } else {
            None
        };
        if let Some(cache) = cache {
            let stamp = Stamp::read(path);
            if let Some(entry) = &mut cache.0
                && stamp.as_ref() == Some(&entry.stamp)
                && Instant::now() < entry.expires
            {
                entry.expires = Instant::now() + QUERY_IDLE;
                if let Some(response) = entry.snapshot.answer(request, query) {
                    if response.error.is_some() {
                        cache.clear();
                    }
                    return response;
                }
                // Keep the compact data across full reads of the same generation.
                let response = Self::load(path, request, query, None);
                if response.error.is_some() {
                    cache.clear();
                }
                return response;
            }
            cache.clear();
            return Self::load(path, request, query, stamp.map(|stamp| (cache, stamp)));
        }
        Self::load(path, request, query, None)
    }

    fn load(
        path: &Path,
        request: &Request,
        query: Option<&str>,
        admission: Option<(&mut Self, Stamp)>,
    ) -> Response {
        let mut snapshot = match Snapshot::open(path) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return Response::error(request.id, format!("index open failed: {error}"));
            }
        };
        let response = snapshot.answer(request, query).expect("complete snapshot");
        if let Some((cache, stamp)) = admission
            && response.error.is_none()
            && Stamp::read(path).as_ref() == Some(&stamp)
        {
            cache.0 = Some(CachedSnapshot {
                snapshot: snapshot.compact(MAX_SNAPSHOT_BYTES),
                stamp,
                expires: Instant::now() + QUERY_IDLE,
            });
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use std::future::ready;
    use tokio::time::advance;

    struct Fixture(PathBuf);

    impl Fixture {
        fn setup(name: &str) -> (Self, IndexWriterGuard, ManagedSession) {
            let base =
                std::env::temp_dir().join(format!("aifs-managed-{name}-{}", std::process::id()));
            fs::create_dir(&base).unwrap();
            let fixture = Self(base);
            let root = fixture.0.join("root");
            fs::create_dir(&root).unwrap();
            let root = fs::canonicalize(root).unwrap();
            let policy = ScanOptions::default().exclude_name("private");
            let mut guard = IndexWriterGuard::acquire(&fixture.0.join("index")).unwrap();
            let mut writer = FileIndexWriter::new(&mut guard);
            writer.set_root_path(&root);
            writer.set_scan_policy(policy.clone());
            writer.save().unwrap();
            let session = ManagedSession::new(Some(30), Some(AutoScope { root, policy }));
            (fixture, guard, session)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn rpc(state: &mut ManagedSession, guard: &mut IndexWriterGuard, method: &str) -> Response {
        let request = Request {
            id: 1,
            method: method.into(),
            params: json!({"query":"", "limit":1}),
        };
        let index = guard.index_path().to_owned();
        dispatch(&index, &request, Some(guard), &[], Some(state)).response
    }

    async fn tick(state: &mut ManagedSession, guard: &mut IndexWriterGuard, seconds: u64) {
        advance(Duration::from_secs(seconds)).await;
        state
            .next_connection(guard, &[], ready(Ok(())))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn binary_automatic_refresh_invalidates_warm_pages_and_preserves_format() {
        let (fixture, mut guard, mut state) = Fixture::setup("binary");
        let root = fixture.0.join("root");
        {
            let mut writer = FileIndexWriter::open(&mut guard).unwrap();
            writer.use_binary_format();
            writer.save().unwrap();
        }
        assert_eq!(
            rpc(&mut state, &mut guard, "stats").result.unwrap()["files"],
            0
        );
        assert!(matches!(
            state.cache.0.as_ref().unwrap().snapshot,
            Snapshot::Binary(_)
        ));
        fs::create_dir(root.join("private")).unwrap();
        fs::write(root.join("private/hidden"), "hidden").unwrap();
        fs::write(root.join("visible"), "ok").unwrap();
        tick(&mut state, &mut guard, 30).await;
        assert_eq!(state.scheduler.status()["outcome"], "updated");
        assert!(BinaryIndex::open(guard.index_path()).unwrap().is_some());
        assert_eq!(
            rpc(&mut state, &mut guard, "stats").result.unwrap(),
            json!({"files":1,"total_bytes":2})
        );
        let response = rpc(&mut state, &mut guard, "search").result.unwrap();
        assert_eq!(response["files"][0]["path"], "visible");
        fs::remove_file(root.join("visible")).unwrap();
        assert!(rpc(&mut state, &mut guard, "refresh").error.is_none());
        assert_eq!(
            rpc(&mut state, &mut guard, "stats").result.unwrap()["files"],
            0
        );
        assert!(BinaryIndex::open(guard.index_path()).unwrap().is_some());
        tick(&mut state, &mut guard, 16).await;
        assert!(state.cache.0.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn window_filter_preserves_unicode_lowercasing_short_and_tail_matches() {
        let (_fixture, guard, _state) = Fixture::setup("windows");
        let path = guard.index_path();
        fs::write(path, "aifs-index-v1\n1\t1\tfolder/ALPHA\n2\t1\tzzz/\u{130}TEM-\u{6587}\u{4ef6}-\u{39f}\u{3a3}\n").unwrap();
        let store = FileIndexStore::open(path).unwrap();
        let windows = NameWindows::build(&store);
        for query in [
            "",
            "a",
            "AL",
            "PHA",
            "\u{130}tem",
            "i\u{307}t",
            "\u{6587}\u{4ef6}",
            "\u{39f}\u{3a3}",
        ] {
            assert!(store.matching_files(query).next().is_some(), "{query}");
            assert!(windows.may_contain(query), "{query}");
        }
        assert!(!windows.may_contain("folder"));
        assert!(!windows.may_contain("absent"));
    }

    #[tokio::test(start_paused = true)]
    async fn oversize_snapshot_only_answers_proven_prefix_hits_and_global_totals() {
        let (_fixture, guard, mut state) = Fixture::setup("prefix");
        let path = guard.index_path();
        let mut index = String::from("aifs-index-v1\n");
        for i in 0..1024 {
            use std::fmt::Write;
            writeln!(index, "2\t1\ta{i:04}").unwrap();
        }
        index.push_str("3\t1\tz-last\n");
        fs::write(path, index).unwrap();
        let store = FileIndexStore::open(path).unwrap();
        let mut snapshot = Snapshot::Full { store, total: None }.compact(1);
        let mut request = Request {
            id: 7,
            method: "stats".into(),
            params: json!({}),
        };
        assert_eq!(
            snapshot.answer(&request, None).unwrap().result.unwrap(),
            json!({"files":1025,"total_bytes":2051})
        );
        request.method = "search".into();
        request.params = json!({"query":"a", "limit":2});
        let result = snapshot
            .answer(&request, Some("A"))
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result["files"][1]["path"], "a0001");
        request.params = json!({"query":"last", "limit":1});
        assert!(snapshot.answer(&request, Some("last")).is_none());
        state.cache.0 = Some(CachedSnapshot {
            snapshot,
            stamp: Stamp::read(path).unwrap(),
            expires: Instant::now() + QUERY_IDLE,
        });
        let result = QueryCache::answer(path, &request, Some(&mut state.cache))
            .result
            .unwrap();
        assert_eq!(result["files"][0]["path"], "z-last");
    }

    #[tokio::test(start_paused = true)]
    async fn warm_reads_reuse_totals_then_evict_without_an_incoming_request() {
        let (_fixture, mut guard, mut state) = Fixture::setup("expiry");
        assert_eq!(
            rpc(&mut state, &mut guard, "stats").result.unwrap()["files"],
            0
        );
        advance(Duration::from_secs(12)).await;
        assert!(rpc(&mut state, &mut guard, "search").error.is_none());
        assert!(state.cache.0.is_some());
        tick(&mut state, &mut guard, 4).await;
        assert!(state.cache.0.is_some());
        state
            .next_connection(&mut guard, &[], async {
                tokio::time::sleep(Duration::from_secs(12)).await;
                Ok(())
            })
            .await
            .unwrap();
        assert!(state.cache.0.is_none());
        assert_eq!(state.scheduler.status()["outcome"], "never");
    }

    #[tokio::test(start_paused = true)]
    async fn due_refresh_precedes_ready_read_and_retains_last_success_after_failure() {
        let (fixture, mut guard, mut state) = Fixture::setup("recovery");
        let root = fixture.0.join("root");
        let hidden = fixture.0.join("moved");
        fs::create_dir(root.join("private")).unwrap();
        fs::write(root.join("private/secret"), "secret").unwrap();
        fs::write(root.join("first"), "a").unwrap();
        fs::write(root.join("second"), "b").unwrap();
        let runtime = root.join("state");
        fs::write(&runtime, "managed").unwrap();
        assert!(rpc(&mut state, &mut guard, "stats").error.is_none());
        advance(Duration::from_secs(30)).await;
        state
            .next_connection(&mut guard, std::slice::from_ref(&runtime), ready(Ok(())))
            .await
            .unwrap();
        assert!(state.cache.0.is_none());
        assert_eq!(state.scheduler.status()["summary"]["added"], 2);
        let success = state.scheduler.status()["last_success_unix_seconds"].clone();
        fs::remove_file(runtime).unwrap();
        let bytes = fs::read(guard.index_path()).unwrap();
        fs::rename(&root, &hidden).unwrap();
        tick(&mut state, &mut guard, 30).await;
        let failed = rpc(&mut state, &mut guard, "refresh_status")
            .result
            .unwrap();
        assert_eq!(failed["outcome"], "failed");
        assert_eq!(failed["last_success_unix_seconds"], success);
        assert_eq!(failed["error"], "index root unavailable");
        assert_eq!(fs::read(guard.index_path()).unwrap(), bytes);
        fs::rename(hidden, &root).unwrap();
        fs::write(root.join("first"), "larger").unwrap();
        fs::remove_file(root.join("second")).unwrap();
        fs::write(root.join("third"), "new").unwrap();
        tick(&mut state, &mut guard, 29).await;
        assert_eq!(state.scheduler.status(), failed);
        tick(&mut state, &mut guard, 1).await;
        assert_eq!(
            state.scheduler.status()["summary"],
            json!({"added":1,"removed":1,"updated":1,"unchanged":0,"scanned_files":2})
        );
        let saved = fs::read(guard.index_path()).unwrap();
        // A distinguishable but equivalent v1 encoding proves an unchanged scan did not save.
        let mut alternate = saved;
        alternate.extend_from_slice(b"\n");
        fs::write(guard.index_path(), &alternate).unwrap();
        tick(&mut state, &mut guard, 30).await;
        assert_eq!(state.scheduler.status()["outcome"], "unchanged");
        assert_eq!(fs::read(guard.index_path()).unwrap(), alternate);
    }

    #[tokio::test(start_paused = true)]
    async fn only_successful_writes_reset_deadline_and_status_does_no_io() {
        let (fixture, mut guard, mut state) = Fixture::setup("reset");
        tick(&mut state, &mut guard, 29).await;
        assert!(rpc(&mut state, &mut guard, "refresh").error.is_none());
        tick(&mut state, &mut guard, 29).await;
        assert!(rpc(&mut state, &mut guard, "index_status").error.is_none());
        assert_eq!(state.scheduler.status()["outcome"], "never");
        fs::remove_dir(fixture.0.join("root")).unwrap();
        assert!(rpc(&mut state, &mut guard, "reindex").error.is_some());
        tick(&mut state, &mut guard, 1).await;
        assert_eq!(state.scheduler.status()["outcome"], "failed");
        fs::remove_file(guard.index_path()).unwrap();
        fs::create_dir(guard.index_path()).unwrap();
        assert_eq!(
            rpc(&mut state, &mut guard, "refresh_status")
                .result
                .unwrap(),
            state.scheduler.status()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn changed_or_missing_scope_fails_closed_and_invalidates_stale_reads() {
        let (fixture, mut guard, mut state) = Fixture::setup("scope");
        let root = fs::canonicalize(fixture.0.join("root")).unwrap();
        let other = fs::canonicalize(&fixture.0).unwrap();
        assert!(rpc(&mut state, &mut guard, "stats").error.is_none());
        fs::write(
            guard.index_path(),
            b"aifs-index-v1\nmeta\tscan_policy\tbogus\n",
        )
        .unwrap();
        assert!(rpc(&mut state, &mut guard, "search").error.is_some());
        assert!(state.cache.0.is_none());
        for (path, policy) in [
            (&root, None),
            (&root, Some(ScanOptions::default())),
            (&other, Some(ScanOptions::default().exclude_name("private"))),
        ] {
            let mut writer = FileIndexWriter::new(&mut guard);
            writer.set_root_path(path);
            if let Some(policy) = policy {
                writer.set_scan_policy(policy);
            }
            writer.save().unwrap();
            let before = fs::read(guard.index_path()).unwrap();
            tick(&mut state, &mut guard, 30).await;
            assert_eq!(state.scheduler.status()["outcome"], "failed");
            assert_eq!(fs::read(guard.index_path()).unwrap(), before);
        }
    }
}
