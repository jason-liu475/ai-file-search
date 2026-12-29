use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ai_file_search_indexer::{IndexArtifacts, ScanOptions, Scanner};

#[test]
fn reports_each_entered_directory_once_and_preserves_indexed_scan_results() {
    let dir = TestDir::new_in(Path::new("target"));
    assert!(dir.0.is_relative());
    dir.write("docs/nested/file");
    dir.write("docs/ignored/hidden");
    dir.write("ignored/child/hidden");
    dir.write("index.bin");
    dir.write("index.bin.lock");
    dir.write(".index.bin.aifs-tmp-new");
    dir.write("docs/state");
    dir.write("docs/.state.aifs-tmp-new");
    dir.write("state");
    fs::create_dir(dir.0.join("empty")).unwrap();
    let scanner = Scanner::new(ScanOptions::default().exclude_name("ignored"));
    let index = dir.0.join("index.bin");
    let runtime = [dir.0.join("docs/state")];
    let mut entered = Vec::new();
    let files = scanner
        .scan_with_directories(&dir.0, &index, &runtime, |path| {
            assert!(path.is_absolute());
            entered.push(path.to_path_buf());
        })
        .unwrap();

    let root = dir.0.canonicalize().unwrap();
    assert_eq!(entered[0], root);
    entered.sort();
    assert_eq!(
        entered,
        [
            root.clone(),
            root.join("docs"),
            root.join("docs/nested"),
            root.join("empty"),
        ]
    );
    assert_eq!(
        files,
        scanner
            .scan_for_index_with_artifacts(&dir.0, &index, &runtime)
            .unwrap()
    );
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].relative_path.as_normalized(), "docs/nested/file");
    assert_eq!(files[1].relative_path.as_normalized(), "state");
}

#[test]
fn callback_runs_before_reading_the_root_and_its_children() {
    let dir = TestDir::new();
    let root = dir.0.canonicalize().unwrap();
    let mut entered = Vec::new();
    let files = Scanner::new(ScanOptions::default())
        .scan_with_directories(&dir.0, &dir.0.join("index"), &[], |path| {
            entered.push(path.to_path_buf());
            if path == root {
                fs::create_dir(path.join("child")).unwrap();
            } else {
                fs::write(path.join("new"), "data").unwrap();
            }
        })
        .unwrap();
    assert_eq!(entered, [root.clone(), root.join("child")]);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].relative_path.as_normalized(), "child/new");
}

#[cfg(any(unix, windows))]
#[test]
fn full_scans_skip_directory_links_and_reject_a_link_as_root() {
    let other = TestDir::new();
    let dir = TestDir::new();
    other.write("outside/file");
    dir.write("regular");
    let link = dir.0.join("link");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("pwsh.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(
                "New-Item -ItemType Junction -Path $env:AIFS_LINK -Target $env:AIFS_TARGET \
                 -ErrorAction Stop | Out-Null",
            )
            .env("AIFS_LINK", &link)
            .env("AIFS_TARGET", &other.0)
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&other.0, &link).unwrap();
        symlink(other.0.join("outside/file"), dir.0.join("file-link")).unwrap();
    }

    let scanner = Scanner::new(ScanOptions::default());
    let index = dir.0.join("index");
    let mut entered = Vec::new();
    let files = scanner
        .scan_with_directories(&dir.0, &index, &[], |path| entered.push(path.to_path_buf()))
        .unwrap();
    assert_eq!(entered, [dir.0.canonicalize().unwrap()]);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].relative_path.as_normalized(), "regular");
    assert_eq!(scanner.scan(&dir.0).unwrap(), files);
    assert_eq!(scanner.scan_for_index(&dir.0, &index).unwrap(), files);
    assert!(scanner.scan(&link).is_err());
    assert!(
        scanner
            .scan_with_directories(&link, &index, &[], |_| panic!("entered link"))
            .is_err()
    );
    #[cfg(windows)]
    fs::remove_dir(link).unwrap();
}

#[test]
fn only_windows_reserves_the_adjacent_checkpoint_and_its_publications() {
    let dir = TestDir::new();
    let index = dir.0.join("index.bin");
    let root = dir.0.canonicalize().unwrap();
    let reserved = [
        "index.bin.aifs-usn",
        ".index.bin.aifs-usn.aifs-tmp-new",
        ".INDEX.BIN.AIFS-USN.AIFS-TMP-old",
    ];
    let user = [
        ".aifs-usn",
        "other.aifs-usn",
        "index.bin.aifs-usn.bak",
        "sub/index.bin.aifs-usn",
        "sub/.index.bin.aifs-usn.aifs-tmp-new",
    ];
    #[cfg(windows)]
    assert_eq!(
        ai_file_search_indexer::usn_checkpoint_path(&index),
        dir.0.join(reserved[0])
    );

    // The watcher resolves names before the first checkpoint is published.
    let artifacts = IndexArtifacts::resolve(&index, &[]).unwrap();
    for name in reserved {
        assert_eq!(artifacts.excludes(&root.join(name)), cfg!(windows));
    }
    for name in user {
        assert!(!artifacts.excludes(&root.join(name)));
    }
    let paths: Vec<_> = reserved.into_iter().chain(user).map(String::from).collect();
    for name in &paths {
        dir.write(name);
    }
    let scanner = Scanner::new(ScanOptions::default());
    let files = scanner.scan_for_index(&dir.0, &index).unwrap();
    assert_eq!(scanner.scan(&dir.0).unwrap().len(), paths.len());
    let changes = scanner.inspect_paths(&dir.0, &index, &[], &paths).unwrap();
    assert_eq!(changes.len(), paths.len());
    for (id, file) in &changes {
        let excluded = cfg!(windows) && reserved.contains(&id.as_normalized());
        assert_eq!(file.is_none(), excluded, "{id:?}");
    }
    let visible: Vec<_> = changes.into_iter().filter_map(|(_, file)| file).collect();
    assert_eq!(files, visible);
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        Self::new_in(&std::env::temp_dir())
    }

    fn new_in(parent: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent).unwrap();
        let path = parent.join(format!(
            "aifs-directory-scan-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "data").unwrap();
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
