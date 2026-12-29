#![cfg(any(windows, target_os = "linux", target_os = "macos"))]

use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ai_file_search_daemon::send_ipc_request;
use ai_file_search_daemon::service::SERVICE_STATE_ENV;
use ai_file_search_indexer::{BinaryIndex, FileIndexWriter, IndexWriterGuard, ScanOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

#[cfg(windows)]
#[path = "native_watch_tests/usn.rs"]
mod usn;

const WAIT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(20);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[tokio::test]
async fn watch_publishes_create_resize_rename_and_delete() {
    let fixture = Fixture::new(false);
    let initial = fixture.start().await;
    let original = fixture.root.join("note.txt");
    let renamed = fixture.root.join("renamed.txt");

    fs::write(&original, "a").unwrap();
    fixture.wait_for_files(&[("note.txt", 1)]).await;
    fs::write(&original, "longer").unwrap();
    fixture.wait_for_files(&[("note.txt", 6)]).await;
    fs::rename(&original, &renamed).unwrap();
    fixture.wait_for_files(&[("renamed.txt", 6)]).await;
    fs::remove_file(&renamed).unwrap();
    fixture.wait_for_files(&[]).await;

    let status = fixture.watch_status().await;
    // A backend may have to rescan when it cannot supply individual paths.
    assert!(
        (status.batches > initial.batches && status.changed_paths > initial.changed_paths)
            || status.full_scans > initial.full_scans,
        "no watch progress: {initial:?} -> {status:?}"
    );
    fixture.stop().await;
    fixture.assert_saved(&[]);
}

#[tokio::test]
async fn watch_ready_includes_changes_made_while_stopped() {
    let fixture = Fixture::new(false);
    let removed = fixture.root.join("old.txt");
    let resized = fixture.root.join("stay.txt");
    fs::write(&removed, "old").unwrap();
    fs::write(&resized, "x").unwrap();
    let before = [("old.txt", 3), ("stay.txt", 1)];
    fixture.start().await;
    assert_eq!(files(&fixture.search("").await), before);
    fixture.stop().await;

    fs::remove_file(removed).unwrap();
    fs::write(resized, "bigger").unwrap();
    fs::write(fixture.root.join("new.txt"), "new").unwrap();
    fixture.assert_saved(&before);

    // Once ready is advertised, the first search must already see the new snapshot.
    fixture.start().await;
    let after = [("new.txt", 3), ("stay.txt", 6)];
    assert_eq!(files(&fixture.search("").await), after);
    fixture.stop().await;
    fixture.assert_saved(&after);
}

#[tokio::test]
async fn watch_moves_a_whole_subtree_and_keeps_watching_it() {
    let fixture = Fixture::new(false);
    let old = fixture.root.join("old");
    let new = fixture.root.join("new");
    fs::create_dir_all(old.join("nested")).unwrap();
    fs::write(old.join("a.txt"), "a").unwrap();
    fs::write(old.join("nested/b.txt"), "bb").unwrap();
    fixture.start().await;
    assert_eq!(
        files(&fixture.search("").await),
        [("old/a.txt", 1), ("old/nested/b.txt", 2)]
    );

    fs::rename(old, &new).unwrap();
    fixture
        .wait_for_files(&[("new/a.txt", 1), ("new/nested/b.txt", 2)])
        .await;
    fs::write(new.join("nested/b.txt"), "changed").unwrap();
    let after = [("new/a.txt", 1), ("new/nested/b.txt", 7)];
    fixture.wait_for_files(&after).await;
    fixture.stop().await;
    fixture.assert_saved(&after);
}

#[tokio::test]
async fn watch_reattaches_after_the_root_is_moved_away_and_replaced() {
    let fixture = Fixture::new(false);
    fs::write(fixture.root.join("original"), "123").unwrap();
    fixture.start().await;
    fs::rename(&fixture.root, fixture.path.join("offline")).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let status = fixture.rpc("watch_status", json!({})).await;
        if status["ready"] == false && status["errors"].as_u64().unwrap() > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        sleep(POLL).await;
    }
    assert_eq!(files(&fixture.search("").await), [("original", 3)]);
    fs::create_dir(&fixture.root).unwrap();
    fs::write(fixture.root.join("replacement"), "r").unwrap();
    fixture.wait_for_files(&[("replacement", 1)]).await;
    fs::write(fixture.root.join("replacement"), "recovered").unwrap();
    fixture.wait_for_files(&[("replacement", 9)]).await;
    fixture.stop().await;
}

#[tokio::test]
async fn watch_coalesces_repeated_writes_without_rescanning_the_tree() {
    let fixture = Fixture::new(false);
    let initial = fixture.start().await;
    let file = fixture.root.join("hot.txt");
    for size in 1..=128 {
        fs::write(&file, vec![b'x'; size]).unwrap();
    }
    fixture.wait_for_files(&[("hot.txt", 128)]).await;
    let status = fixture.watch_status().await;
    assert_eq!(status.full_scans, initial.full_scans);
    assert!(status.batches > initial.batches);
    fixture.stop().await;
}

#[tokio::test]
async fn watch_excludes_its_own_publications_and_settles() {
    let fixture = Fixture::new(true);
    let root = &fixture.root;
    fs::create_dir(root.join("ignored")).unwrap();
    fs::create_dir(root.join("user")).unwrap();
    fs::write(root.join(".index.bin.aifs-tmp-old"), "reserved").unwrap();
    fixture.start().await;
    assert!(files(&fixture.search("").await).is_empty());

    fs::write(root.join(".index.bin.aifs-tmp-new"), "reserved").unwrap();
    fs::write(root.join(".state.json.aifs-tmp-new.tmp"), "reserved").unwrap();
    fs::write(root.join("ignored/secret.txt"), "excluded").unwrap();
    fs::write(root.join("user/index.bin"), "data").unwrap();
    fs::write(root.join("user/state.json"), "ok").unwrap();
    let expected = [("user/index.bin", 4), ("user/state.json", 2)];
    fixture.wait_for_files(&expected).await;

    // A correct search alone cannot detect an endless stream of no-op batches.
    // Allow late/coalesced events, but require a continuous quiet window.
    let mut last = fixture.watch_status().await;
    let mut stable_since = Instant::now();
    let deadline = stable_since + WAIT;
    while stable_since.elapsed() < Duration::from_millis(750) {
        sleep(POLL).await;
        let current = fixture.watch_status().await;
        assert!(
            Instant::now() < deadline,
            "watch did not settle: {current:?}"
        );
        if current != last {
            stable_since = Instant::now();
            last = current;
        }
    }
    assert_eq!(files(&fixture.search("").await), expected);
    fixture.stop().await;
    fixture.assert_saved(&expected);
}

#[tokio::test]
#[ignore = "real write-to-search latency; run with --release -- --ignored --nocapture"]
async fn watch_write_to_search_latency() {
    let fixture = Fixture::new(false);
    fixture.start().await;
    let path = fixture.root.join("latency.txt");
    // The client's OS timer can add a full tick. Compare continuous IPC
    // probes with a low-load polling client; never change the system timer.
    let continuous = std::env::var_os("AIFS_WATCH_CONTINUOUS").is_some();
    let mut samples = Vec::new();
    for size in 1..=20_u64 {
        let contents = vec![b'x'; usize::try_from(size).unwrap()];
        let started = Instant::now();
        fs::write(&path, contents).unwrap();
        loop {
            let result = fixture.search("latency.txt").await;
            if files(&result) == [("latency.txt", size)] {
                samples.push(started.elapsed());
                break;
            }
            assert!(
                started.elapsed() < WAIT,
                "size {size} not visible: {result}"
            );
            if !continuous {
                sleep(Duration::from_millis(2)).await;
            }
        }
    }
    fixture.stop().await;
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    eprintln!(
        "watch write to IPC search (continuous={continuous}, n={}): P50={:?} P95={:?}",
        samples.len(),
        percentile(50),
        percentile(95)
    );
}

fn files(result: &Value) -> Vec<(&str, u64)> {
    result["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap(),
                file["size_bytes"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct WatchStatus {
    active: bool,
    ready: bool,
    full_scans: u64,
    #[cfg(windows)]
    usn_replays: u64,
    #[cfg(windows)]
    usn_startup_us: u64,
    #[cfg(windows)]
    usn_checkpoint: bool,
    #[cfg(windows)]
    usn_fallback: Option<String>,
    batches: u64,
    changed_paths: u64,
    errors: u64,
}

struct Fixture {
    path: PathBuf,
    root: PathBuf,
    index: PathBuf,
    state: PathBuf,
    endpoint: String,
}

impl Fixture {
    fn new(artifacts_in_root: bool) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!("aifs-nw-{}-{nonce:x}-{seq}", std::process::id());
        #[cfg(windows)]
        let path = std::env::temp_dir().join(&name);
        #[cfg(unix)]
        let path = PathBuf::from("/tmp").join(&name);
        fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        #[cfg(unix)]
        let path = fs::canonicalize(path).unwrap();
        let root = path.join("root");
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let artifacts = if artifacts_in_root { &root } else { &path };
        let state = artifacts.join("state.json");
        let index = artifacts.join("index.bin");
        let endpoint = if cfg!(windows) {
            name
        } else {
            artifacts.join("s.sock").to_string_lossy().into_owned()
        };
        {
            let mut guard = IndexWriterGuard::acquire(&index).unwrap();
            let mut writer = FileIndexWriter::new(&mut guard);
            writer.set_root_path(fs::canonicalize(&root).unwrap());
            writer.set_scan_policy(ScanOptions::default().exclude_name("ignored"));
            writer.use_binary_format();
            writer.save().unwrap();
        }
        Self {
            path,
            root,
            index,
            state,
            endpoint,
        }
    }

    fn command(&self, action: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ai-file-search-daemon"));
        command
            .current_dir(&self.path)
            .env(SERVICE_STATE_ENV, &self.state)
            .args(["service", action]);
        command
    }

    fn status(&self) -> Value {
        let output = self.command("status").arg("--json").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn launch(&self) {
        let stderr = self.path.join("start.stderr");
        let start = self
            .command("start")
            .arg(&self.index)
            .args(["--watch", "--endpoint", &self.endpoint])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap())
            .status()
            .unwrap();
        assert!(start.success(), "{}", fs::read_to_string(stderr).unwrap());
    }

    async fn start(&self) -> WatchStatus {
        self.launch();
        let service = self.status();
        assert_eq!(service["status"], "running", "{service}");
        assert_eq!(service["endpoint"], self.endpoint, "{service}");
        assert_eq!(service["watch"], true, "{service}");
        self.wait_for_ready(WAIT).await
    }

    async fn wait_for_ready(&self, wait: Duration) -> WatchStatus {
        let deadline = Instant::now() + wait;
        loop {
            let status = self.watch_status().await;
            if status.ready {
                #[cfg(windows)]
                assert!(
                    status.full_scans > 0 || status.usn_replays > 0,
                    "{status:?}"
                );
                #[cfg(not(windows))]
                assert!(status.full_scans > 0, "{status:?}");
                return status;
            }
            assert!(Instant::now() < deadline, "watch not ready: {status:?}");
            sleep(POLL).await;
        }
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let request = json!({"id": 1, "method": method, "params": params}).to_string();
        let line = timeout(Duration::from_secs(3), async {
            loop {
                match send_ipc_request(&self.endpoint, &request).await {
                    Ok(line) => break line,
                    Err(e) if cfg!(windows) && e.raw_os_error() == Some(231) => sleep(POLL).await,
                    Err(e) => panic!("{method} failed: {e}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} timed out"));
        let mut response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], 1, "{response}");
        assert!(response["result"].is_object(), "{method}: {response}");
        response["result"].take()
    }

    async fn watch_status(&self) -> WatchStatus {
        let result = self.rpc("watch_status", json!({})).await;
        #[cfg(windows)]
        assert!(result.get("usn_fallback").is_some(), "missing usn_fallback");
        let status: WatchStatus = serde_json::from_value(result).unwrap();
        assert!(status.active, "{status:?}");
        assert_eq!(status.errors, 0, "{status:?}");
        status
    }

    async fn search(&self, query: &str) -> Value {
        self.rpc("search", json!({"query": query})).await
    }

    async fn wait_for_files(&self, expected: &[(&str, u64)]) {
        let deadline = Instant::now() + WAIT;
        loop {
            // An empty query captures old and new names in the same generation.
            let result = self.search("").await;
            if files(&result) == expected {
                return;
            }
            if Instant::now() >= deadline {
                let status = self.watch_status().await;
                panic!("expected {expected:?}, got {result}; watch: {status:?}");
            }
            sleep(POLL).await;
        }
    }

    async fn stop(&self) {
        let stop = self.command("stop").output().unwrap();
        assert!(stop.status.success(), "{stop:?}");
        assert!(!self.state.exists());
        assert_eq!(self.status()["status"], "stopped");
        let ping = r#"{"id":1,"method":"ping","params":{}}"#;
        let error = timeout(
            Duration::from_secs(2),
            send_ipc_request(&self.endpoint, ping),
        )
        .await
        .unwrap()
        .expect_err("endpoint still accepts requests after service stop");
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ),
            "{error}"
        );
        IndexWriterGuard::acquire(&self.index).expect("service did not release the writer");
    }

    fn assert_saved(&self, expected: &[(&str, u64)]) {
        let mut index = BinaryIndex::open(&self.index).unwrap().unwrap();
        let saved = index.search("", expected.len() + 1).unwrap();
        let actual: Vec<_> = saved
            .iter()
            .map(|f| (f.relative_path.as_normalized(), f.size_bytes))
            .collect();
        assert_eq!(actual, expected);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.state.exists()
            && !self
                .command("stop")
                .output()
                .is_ok_and(|stop| stop.status.success())
        {
            eprintln!("service stop failed; retained {}", self.state.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}
