//! Restart the real watched service. Set `AIFS_REQUIRE_USN=1` on an NTFS runner
//! with journal access to make an unavailable initial checkpoint a failure.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Fixture, WatchStatus, files};

impl WatchStatus {
    fn assert_full_scan(&self) {
        assert!(self.full_scans > 0, "{self:?}");
        assert_eq!(self.usn_replays, 0, "{self:?}");
    }

    fn assert_fallback(&self) {
        self.assert_full_scan();
        assert!(
            self.usn_fallback
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty()),
            "expected a fallback reason: {self:?}"
        );
    }

    fn assert_rebuilt(&self, had_checkpoint: bool) {
        self.assert_fallback();
        if had_checkpoint {
            assert!(self.usn_checkpoint, "checkpoint not rebuilt: {self:?}");
        }
    }

    fn initial_checkpoint(&self) -> bool {
        self.assert_full_scan();
        if !self.usn_checkpoint {
            assert_ne!(
                std::env::var("AIFS_REQUIRE_USN").as_deref(),
                Ok("1"),
                "USN checkpoint required: {self:?}"
            );
            self.assert_fallback();
        }
        self.usn_checkpoint
    }

    fn assert_catch_up(&self, had_checkpoint: bool) {
        if had_checkpoint {
            assert_eq!(self.usn_replays, 1, "{self:?}");
            assert_eq!(self.full_scans, 0, "{self:?}");
            assert!(
                self.usn_checkpoint && self.usn_fallback.is_none(),
                "{self:?}"
            );
        } else {
            self.assert_fallback();
        }
    }
}

impl Fixture {
    fn checkpoint(&self) -> PathBuf {
        let mut path = self.index.clone();
        path.as_mut_os_string().push(".aifs-usn");
        path
    }

    async fn check_generation(&self, expected: &[(&str, u64)]) -> WatchStatus {
        let status = self.start().await;
        // The first query after ready must see the offline changes, without retries.
        assert_eq!(files(&self.search("").await), expected);
        self.stop().await;
        self.assert_saved(expected);
        if status.usn_checkpoint {
            assert!(fs::metadata(self.checkpoint()).unwrap().len() > 0);
        }
        status
    }

    async fn initial_scan(&self, expected: &[(&str, u64)]) -> bool {
        self.check_generation(expected).await.initial_checkpoint()
    }
}

#[tokio::test]
async fn replays_offline_file_changes_in_known_directories() {
    let fixture = Fixture::new(false);
    let root = &fixture.root;
    let deep = root.join("a/b/c");
    let other = root.join("other");
    let ignored = root.join("ignored/nested");
    for dir in [&deep, &other, &ignored, &root.join("empty")] {
        fs::create_dir_all(dir).unwrap();
    }
    for name in ["delete", "hide", "move", "old", "resize"] {
        fs::write(deep.join(name), "x").unwrap();
    }
    fs::write(other.join("keep"), "ok").unwrap();
    fs::write(ignored.join("hidden"), "abc").unwrap();
    let available = fixture
        .initial_scan(&[
            ("a/b/c/delete", 1),
            ("a/b/c/hide", 1),
            ("a/b/c/move", 1),
            ("a/b/c/old", 1),
            ("a/b/c/resize", 1),
            ("other/keep", 2),
        ])
        .await;

    fs::write(deep.join("added"), "new").unwrap();
    fs::write(deep.join("resize"), "longer").unwrap();
    fs::rename(deep.join("old"), deep.join("renamed")).unwrap();
    fs::rename(deep.join("move"), other.join("moved")).unwrap();
    fs::remove_file(deep.join("delete")).unwrap();
    fs::write(root.join("empty/first"), "1").unwrap();
    fs::write(ignored.join("new"), "excluded").unwrap();
    fs::rename(deep.join("hide"), ignored.join("hide")).unwrap();
    fs::rename(ignored.join("hidden"), deep.join("visible")).unwrap();

    fixture
        .check_generation(&[
            ("a/b/c/added", 3),
            ("a/b/c/renamed", 1),
            ("a/b/c/resize", 6),
            ("a/b/c/visible", 3),
            ("empty/first", 1),
            ("other/keep", 2),
            ("other/moved", 1),
        ])
        .await
        .assert_catch_up(available);
}

#[tokio::test]
async fn replays_after_an_online_watch_publication_and_offline_changes() {
    let fixture = Fixture::new(false);
    let existing = fixture.root.join("existing");
    fs::write(&existing, "x").unwrap();
    let available = fixture.start().await.initial_checkpoint();
    fs::write(fixture.root.join("online"), "live").unwrap();
    let published = [("existing", 1), ("online", 4)];
    fixture.wait_for_files(&published).await;
    fixture.stop().await;
    fixture.assert_saved(&published);

    // Leave the online write untouched: replay must preserve that generation.
    fs::write(existing, "longer").unwrap();
    fs::write(fixture.root.join("offline"), "new").unwrap();
    fixture
        .check_generation(&[("existing", 6), ("offline", 3), ("online", 4)])
        .await
        .assert_catch_up(available);
}

#[tokio::test]
async fn moved_tree_forces_scan_then_replays_under_the_new_path() {
    let fixture = Fixture::new(false);
    let old = fixture.root.join("old");
    let new = fixture.root.join("new");
    fs::create_dir_all(old.join("nested")).unwrap();
    fs::write(old.join("nested/file"), "x").unwrap();
    let available = fixture.initial_scan(&[("old/nested/file", 1)]).await;

    fs::rename(old, &new).unwrap();
    let rebuilt = fixture.check_generation(&[("new/nested/file", 1)]).await;
    rebuilt.assert_rebuilt(available);

    fs::write(new.join("nested/file"), "changed").unwrap();
    fixture
        .check_generation(&[("new/nested/file", 7)])
        .await
        .assert_catch_up(rebuilt.usn_checkpoint);
}

#[tokio::test]
async fn corrupt_checkpoint_is_rebuilt_before_the_next_replay() {
    let fixture = Fixture::new(false);
    let file = fixture.root.join("file");
    fs::write(&file, "a").unwrap();
    let available = fixture.initial_scan(&[("file", 1)]).await;

    if available {
        // Preserve the eight-byte magic so this remains an owned checkpoint.
        let mut bytes = fs::read(fixture.checkpoint()).unwrap();
        assert!(bytes.len() > 8);
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(fixture.checkpoint(), bytes).unwrap();
    }
    fs::write(&file, "bb").unwrap();
    let rebuilt = fixture.check_generation(&[("file", 2)]).await;
    rebuilt.assert_rebuilt(available);

    fs::remove_file(file).unwrap();
    fixture
        .check_generation(&[])
        .await
        .assert_catch_up(rebuilt.usn_checkpoint);
}

#[tokio::test]
async fn foreign_checkpoint_file_is_not_overwritten() {
    let fixture = Fixture::new(false);
    fixture.initial_scan(&[]).await;
    let foreign = b"unrelated user data";
    fs::write(fixture.checkpoint(), foreign).unwrap();
    fs::write(fixture.root.join("added"), "x").unwrap();

    let status = fixture.check_generation(&[("added", 1)]).await;
    status.assert_fallback();
    assert!(!status.usn_checkpoint, "{status:?}");
    assert_eq!(fs::read(fixture.checkpoint()).unwrap(), foreign);
}

#[tokio::test]
async fn replaced_snapshot_with_the_same_scope_requires_a_scan() {
    let fixture = Fixture::new(false);
    let replacement = fixture.path.join("replacement.bin");
    fs::copy(&fixture.index, &replacement).unwrap();
    fs::write(fixture.root.join("untouched"), "abc").unwrap();
    let expected = [("untouched", 3)];
    let available = fixture.initial_scan(&expected).await;

    // An empty, valid replacement has no record for the unchanged file.
    // Replaying only events since the original checkpoint would miss it.
    fs::rename(replacement, &fixture.index).unwrap();
    fixture.assert_saved(&[]);
    fixture
        .check_generation(&expected)
        .await
        .assert_rebuilt(available);
}

#[tokio::test]
async fn changed_artifact_scope_requires_a_scan_even_with_the_same_snapshot() {
    let mut fixture = Fixture::new(false);
    let name = ".state.json.aifs-tmp-stale";
    fs::write(fixture.root.join(name), "x").unwrap();
    let available = fixture.initial_scan(&[(name, 1)]).await;

    // Only the state location changes. The untouched file is now reserved.
    fixture.state = fixture.root.join("state.json");
    fixture
        .check_generation(&[])
        .await
        .assert_rebuilt(available);
}

async fn timed_start(fixture: &Fixture, expected: &[(&str, u64)]) -> (Duration, WatchStatus) {
    let start = Instant::now();
    fixture.launch();
    let status = fixture.wait_for_ready(Duration::from_secs(90)).await;
    let elapsed = start.elapsed();

    // Exclude correctness checks, stop and disk verification from both samples.
    let result = fixture
        .rpc("search", json!({"query": "", "limit": expected.len() + 1}))
        .await;
    assert_eq!(files(&result), expected);
    fixture.stop().await;
    fixture.assert_saved(expected);
    (elapsed, status)
}

#[tokio::test]
#[ignore = "10k real files on NTFS; run with --release -- --ignored --nocapture"]
async fn restart_latency_full_scan_vs_usn() {
    let fixture = Fixture::new(false);
    let mut paths = Vec::new();
    for dir in 0..100 {
        fs::create_dir(fixture.root.join(format!("{dir:02}"))).unwrap();
        for file in 0..100 {
            let path = format!("{dir:02}/{file:02}.dat");
            fs::write(fixture.root.join(&path), "x").unwrap();
            paths.push(path);
        }
    }
    let mut expected: Vec<_> = paths.iter().map(|path| (path.as_str(), 1)).collect();
    let (_, first) = timed_start(&fixture, &expected).await;
    if !first.initial_checkpoint() {
        eprintln!("USN unavailable; no timing comparison");
        return;
    }
    let baseline = fs::read(&fixture.index).unwrap();
    let checkpoint = fs::read(fixture.checkpoint()).unwrap();
    for (path, size) in expected.iter_mut().step_by(1000) {
        fs::write(fixture.root.join(*path), "longer").unwrap();
        *size = 6;
    }
    let mut samples = [[Vec::new(), Vec::new()], [Vec::new(), Vec::new()]];
    for round in 0..7 {
        for replay in [round % 2 == 0, round % 2 != 0] {
            // Same pre-change file identity, snapshot and ten edits. Only
            // the presence of the checkpoint differs between paired starts.
            fs::write(&fixture.index, &baseline).unwrap();
            if replay {
                fs::write(fixture.checkpoint(), &checkpoint).unwrap();
            } else {
                fs::remove_file(fixture.checkpoint()).unwrap();
            }
            let (elapsed, status) = timed_start(&fixture, &expected).await;
            if replay {
                status.assert_catch_up(true);
            } else {
                status.assert_full_scan();
                assert!(status.usn_checkpoint, "{status:?}");
            }
            let [total, worker] = &mut samples[usize::from(replay)];
            total.push(elapsed);
            worker.push(Duration::from_micros(status.usn_startup_us));
        }
    }
    for (name, [mut total, mut worker]) in ["full", "USN"].into_iter().zip(samples) {
        total.sort_unstable();
        worker.sort_unstable();
        eprintln!(
            "{name}: 10k files, ten changes, n=7; median start to ready {:?}, worker {:?}; range {:?}..{:?}",
            total[3], worker[3], total[0], total[6]
        );
    }
}
