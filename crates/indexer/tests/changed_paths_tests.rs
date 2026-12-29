use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ai_file_search_core::PathId;
use ai_file_search_indexer::{IndexedFile, ScanOptions, Scanner};

#[test]
fn inspects_only_requested_files_in_normalized_order_without_duplicates() {
    let dir = TestDir::new();
    dir.write("a/note 1.txt", "first");
    dir.write("a.txt", "second");
    dir.write("unrelated/ignored.txt", "third");
    let changes = dir
        .inspect(&["a/note 1.txt", "absent", "a.txt", "a/note 1.txt", "absent"])
        .unwrap();
    let files = Scanner::new(ScanOptions::default()).scan(&dir.0).unwrap();
    assert_eq!(
        changes,
        [
            (PathId::from_user_path("a.txt"), Some(files[0].clone())),
            (
                PathId::from_user_path("a/note 1.txt"),
                Some(files[1].clone())
            ),
            (PathId::from_user_path("absent"), None),
        ]
    );
    assert!(!dir.0.join("index").exists());
    assert!(!dir.0.join("index.lock").exists());
}

#[test]
fn reports_creation_modification_both_sides_of_a_rename_and_removed_parents() {
    let dir = TestDir::new();
    let old = "docs/old.txt";
    let new = "docs/new.txt";
    assert_eq!(dir.inspect(&[old]).unwrap()[0].1, None);
    dir.write(old, "created");
    let created = dir.inspect(&[old]).unwrap();
    assert_eq!(created[0].1.as_ref().unwrap().size_bytes, 7);
    dir.write(old, "edited");
    let edited = dir.inspect(&[old]).unwrap();
    assert_eq!(edited[0].1.as_ref().unwrap().size_bytes, 6);
    fs::rename(dir.0.join(old), dir.0.join(new)).unwrap();
    let changes = dir.inspect(&[old, new]).unwrap();
    assert_eq!(changes[0].0.as_normalized(), new);
    assert_eq!(changes[0].1.as_ref().unwrap().size_bytes, 6);
    assert_eq!(changes[1], (PathId::from_user_path(old), None));
    fs::remove_file(dir.0.join(new)).unwrap();
    assert_eq!(dir.inspect(&[new]).unwrap()[0].1, None);
    fs::remove_dir(dir.0.join("docs")).unwrap();
    assert_eq!(
        dir.inspect(&[new]).unwrap(),
        [(PathId::from_user_path(new), None)]
    );
}

#[test]
fn bounds_the_raw_batch_before_deduplication() {
    let dir = TestDir::new();
    assert_eq!(
        dir.inspect(&[]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let batch = vec!["missing"; 1025];
    assert_eq!(dir.inspect(&batch[..1024]).unwrap().len(), 1);
    assert_eq!(
        dir.inspect(&batch).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn rejects_invalid_components_even_beyond_a_missing_parent() {
    let dir = TestDir::new();
    for invalid in [
        "",
        " ",
        "\t",
        ".",
        "..",
        "/",
        "/abs",
        "//host/share",
        "a/",
        "a//b",
        "./a",
        "a/.",
        "a/./b",
        "../a",
        "a/..",
        "a/../b",
        "a/ /b",
        "a/\0b",
        r"a\b",
        r"\\host\share",
        r"\\?\C:\file",
        "C:/file",
        "C:file",
        "a/D:file",
        "file:stream",
        "a/file::$DATA",
        "a/.. /b",
        "a/file.",
        "a/file ",
        "a/*",
        "a/?",
        "a/CON",
        "a/Nul.txt",
        "lpt1/file",
        "com9.log",
        "COM\u{b9}.txt",
        "aux .ext",
    ] {
        assert_eq!(
            dir.inspect(&["valid", invalid]).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{invalid:?}"
        );
    }
}

#[test]
fn propagates_an_os_error_after_a_valid_change() {
    let dir = TestDir::new();
    dir.write("a", "valid");
    let too_long = "z".repeat(40_000);
    let expected = fs::symlink_metadata(dir.0.canonicalize().unwrap().join(&too_long)).unwrap_err();
    assert_ne!(expected.kind(), ErrorKind::NotFound);
    let error = dir.inspect(&["a", &too_long]).unwrap_err();
    assert_eq!(error.kind(), expected.kind());
    assert_eq!(error.raw_os_error(), expected.raw_os_error());
}

#[test]
fn rejects_the_entire_batch_for_a_directory_or_a_non_directory_ancestor() {
    let dir = TestDir::new();
    dir.write("a", "valid");
    dir.write("z/file", "present");
    dir.write("index", "unchanged");
    assert_eq!(
        dir.inspect(&["a", "missing", "z"]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert!(dir.inspect(&["a", "z/file/child"]).is_err());
    assert_eq!(
        fs::read_to_string(dir.0.join("index")).unwrap(),
        "unchanged"
    );
    assert!(!dir.0.join("index.lock").exists());
}

#[test]
fn unavailable_root_is_not_a_batch_of_deletions() {
    let dir = TestDir::new();
    let scanner = Scanner::new(ScanOptions::default());
    dir.write("file", "not a root");
    for root in ["absent", "file"] {
        assert!(
            scanner
                .inspect_paths(&dir.0.join(root), &dir.0.join("index"), &[], &["a".into()])
                .is_err()
        );
    }
}

#[test]
fn matches_full_scan_directory_and_adjacent_artifact_exclusions() {
    let dir = TestDir::new();
    let scanner = Scanner::new(ScanOptions::default().exclude_name("private"));
    let index = dir.0.join("index");
    let artifacts = [dir.0.join("state"), dir.0.join("missing/other")];
    let paths = [
        "private/hidden",
        "sub/private/hidden",
        "public/private",
        "index",
        "index.lock",
        ".index.aifs-tmp-1",
        "state",
        ".state.aifs-tmp-2",
        "sub/index",
        "sub/index.lock",
        "sub/.index.aifs-tmp-1",
        "sub/state",
        "sub/.state.aifs-tmp-2",
        "ordinary.tmp",
    ];
    for name in paths {
        dir.write(name, "data");
    }
    let changes = scanner
        .inspect_paths(&dir.0, &index, &artifacts, &paths.map(String::from))
        .unwrap();
    assert_eq!(changes.len(), paths.len());
    let visible: Vec<_> = changes.into_iter().filter_map(|(_, file)| file).collect();
    assert_eq!(visible.len(), 7);
    assert_eq!(
        visible,
        scanner
            .scan_for_index_with_artifacts(&dir.0, &index, &artifacts)
            .unwrap()
    );
    assert!(!dir.0.join("missing").exists());
}

#[cfg(windows)]
#[test]
fn inspects_metadata_without_opening_file_contents() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TestDir::new();
    dir.write("held", "data");
    let path = dir.0.join("held");
    let _held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    assert!(fs::File::open(&path).is_err());
    let changes = dir.inspect(&["held"]).unwrap();
    assert_eq!(changes[0].1.as_ref().unwrap().size_bytes, 4);
}

#[cfg(windows)]
#[test]
fn rejects_case_aliases_of_files_and_ancestors_on_case_insensitive_volumes() {
    let dir = TestDir::new();
    let actual = "Folder/Report.txt";
    dir.write(actual, "file");
    assert!(dir.inspect(&[actual]).unwrap()[0].1.is_some());
    for alias in ["Folder/report.txt", "folder/Report.txt"] {
        if dir.0.join(alias).try_exists().unwrap() {
            assert_eq!(
                dir.inspect(&[alias]).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
            assert_eq!(
                dir.inspect(&[actual, alias]).unwrap_err().kind(),
                ErrorKind::InvalidInput,
                "{alias}"
            );
        } else {
            assert!(dir.inspect(&[alias]).unwrap()[0].1.is_none());
        }
    }
    if dir.0.join("folder").try_exists().unwrap() {
        assert_eq!(
            dir.inspect(&["folder/missing"]).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[cfg(windows)]
#[test]
fn rejects_directory_junctions_even_when_the_requested_child_is_missing() {
    use std::process::Command;

    let other = TestDir::new();
    let dir = TestDir::new();
    other.write("item", "outside");
    dir.write("regular", "inside");
    let link = dir.0.join("link");
    // Junctions exercise reparse handling without requiring symlink privileges.
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:AIFS_LINK -Target $env:AIFS_TARGET -ErrorAction Stop"])
        .env("AIFS_LINK", &link)
        .env("AIFS_TARGET", &other.0)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(dir.inspect(&["regular"]).unwrap()[0].1.is_some());
    for alias in ["link", "link/item", "link/missing"] {
        assert_eq!(
            dir.inspect(&[alias]).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    assert!(
        Scanner::new(ScanOptions::default())
            .inspect_paths(&link, &dir.0.join("index"), &[], &["item".into()])
            .is_err()
    );
    fs::remove_dir(link).unwrap();
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_including_dangling_links_and_does_not_traverse_them() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new();
    let other = TestDir::new();
    other.write("item", "outside");
    symlink(&other.0, dir.0.join("link")).unwrap();
    symlink(other.0.join("item"), dir.0.join("file-link")).unwrap();
    symlink(other.0.join("gone"), dir.0.join("broken")).unwrap();
    dir.write("regular", "inside");
    assert!(dir.inspect(&["regular"]).unwrap()[0].1.is_some());
    for alias in ["link/item", "link/missing", "file-link", "broken"] {
        assert_eq!(
            dir.inspect(&[alias]).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "aifs-changed-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn inspect(&self, names: &[&str]) -> io::Result<Vec<(PathId, Option<IndexedFile>)>> {
        let paths: Vec<_> = names.iter().map(|name| String::from(*name)).collect();
        Scanner::new(ScanOptions::default()).inspect_paths(
            &self.0,
            &self.0.join("index"),
            &[],
            &paths,
        )
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
