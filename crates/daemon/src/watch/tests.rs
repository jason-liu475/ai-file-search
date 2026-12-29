use super::*;
use tokio::time::{advance, timeout};

fn inbox() -> Arc<Inbox> {
    let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    Arc::new(Inbox {
        #[cfg(windows)]
        usn: Mutex::default(),
        artifacts: IndexArtifacts::resolve(&root.join("event-test.aifs"), &[]).unwrap(),
        root,
        policy: ScanOptions::default().exclude_name("private"),
        pending: Mutex::default(),
        wake: Notify::new(),
    })
}

#[tokio::test(start_paused = true)]
async fn fixed_window_deduplicates_and_survives_cancelled_waits() {
    let inbox = inbox();
    inbox.file(Path::new("private/child"));
    inbox.file(Path::new("event-test.aifs"));
    inbox.file(Path::new(".event-test.aifs.aifs-tmp-partial"));
    assert!(inbox.pending.lock().unwrap().deadline.is_none());
    let first = Instant::now();
    inbox.file(Path::new("first"));
    assert!(matches!(inbox.next().await, Batch::Paths(p) if p == ["first"]));
    assert_eq!(Instant::now(), first);
    inbox.file(Path::new("data/b"));
    assert!(
        timeout(Duration::from_millis(2), inbox.next())
            .await
            .is_err()
    );
    inbox.file(Path::new("data/b"));
    inbox.file(Path::new("data/a"));
    let Batch::Paths(paths) = inbox.next().await else {
        panic!("expected paths")
    };
    assert_eq!(paths, ["data/a", "data/b"]);
    assert_eq!(Instant::now() - first, COALESCE);
}

#[tokio::test(start_paused = true)]
async fn overflow_collapses_to_one_full_scan_and_preserves_later_changes() {
    let inbox = inbox();
    for i in 0..=MAX_PATHS {
        inbox.file(Path::new(&format!("name-{i}")));
    }
    assert!(inbox.pending.lock().unwrap().paths.is_empty());
    inbox.file(Path::new("ignored-during-overflow"));
    assert!(matches!(inbox.next().await, Batch::Full));
    inbox.file(Path::new("during-scan"));
    assert!(matches!(inbox.next().await, Batch::Paths(p) if p == ["during-scan"]));
    inbox.edit(|p| p.insert("a".repeat(MAX_BYTES + 1)));
    assert!(matches!(inbox.next().await, Batch::Full));
}

#[tokio::test(start_paused = true)]
async fn registration_failure_has_bounded_backoff_and_success_reenables_watch() {
    let inbox = inbox();
    let mut watch = Some(Watch::new(Arc::clone(&inbox)));
    for delay in [250, 500, 1000, 2000, 4000, 8000, 16000, 32000, 32000] {
        let started = Instant::now();
        assert!(watch.as_mut().unwrap().complete(Some(Outcome {
            full: true,
            attached: false,
            result: Err("registration failed".into()),
        })));
        inbox.reconcile(false);
        inbox.file(Path::new("more"));
        assert!(matches!(Watch::wait(&mut watch).await, Batch::Reattach));
        assert_eq!(Instant::now() - started, Duration::from_millis(delay));
    }
    let mut watch = watch.unwrap();
    assert!(!watch.complete(Some(Outcome {
        full: true,
        attached: true,
        result: Ok(RefreshSummary::default()),
    })));
    assert!(watch.ready && watch.attached && watch.retry.is_none());
    assert_eq!(watch.errors, 9);
    assert_eq!(watch.failures, 0);
    assert_eq!(watch.full_scans, 1);
}

#[tokio::test(start_paused = true)]
async fn idle_health_check_does_not_discard_queued_changes() {
    let inbox = inbox();
    let mut watch = Some(Watch::new(Arc::clone(&inbox)));
    advance(ROOT_CHECK + COALESCE).await;
    inbox.file(Path::new("one"));
    assert!(matches!(Watch::wait(&mut watch).await, Batch::CheckRoot));
    assert!(matches!(Watch::wait(&mut watch).await, Batch::Paths(p) if p == ["one"]));
}
