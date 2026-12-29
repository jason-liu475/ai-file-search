use super::*;
use crate::{FileIndexWriter, IndexWriterGuard};

struct TestFile(PathBuf);

impl TestFile {
    fn create(test: &str, count: usize) -> Self {
        let dir = std::env::temp_dir().join(format!("aifs-bin-{}-{test}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.idx");
        let mut guard = IndexWriterGuard::acquire(&path).unwrap();
        let mut writer = FileIndexWriter::new(&mut guard);
        writer.use_binary_format();
        writer.set_root_path(&dir);
        writer.set_scan_policy(
            ScanOptions::default()
                .exclude_name("one\ntwo")
                .exclude_name(".git"),
        );
        let files = (0..count)
            .map(|i| IndexedFile {
                relative_path: PathId::from_user_path(&format!(
                    "{:06}/Message-{i:07}-\u{6587}\u{4ef6}\u{130}.txt",
                    i / 1000
                )),
                size_bytes: (i + 1) as u64,
                modified_unix_seconds: u64::MAX - i as u64,
            })
            .collect();
        writer.replace_all(files);
        writer.save().unwrap();
        Self(path)
    }
    fn open(&self) -> BinaryIndex {
        BinaryIndex::open(&self.0).unwrap().unwrap()
    }
}

impl Drop for TestFile {
    fn drop(&mut self) {
        std::fs::remove_dir_all(self.0.parent().unwrap()).unwrap();
    }
}

#[test]
fn ordered_results_limits_and_metadata_match_text_semantics() {
    let fixture = TestFile::create("limits", 4097);
    let mut index = fixture.open();
    let full = FileIndexStore::open(&fixture.0).unwrap();
    assert_eq!(full.file_count(), 4097);
    assert_eq!(full.root_path(), fixture.0.parent());
    assert_eq!(
        full.scan_policy(),
        Some(
            &ScanOptions::default()
                .exclude_name(".git")
                .exclude_name("one\ntwo")
        )
    );
    assert_eq!(index.file_count(), full.file_count());
    assert_eq!(index.total_size_bytes(), 4097 * 4098 / 2);
    assert_eq!(index.total_size_bytes(), full.total_size_bytes());
    for query in [
        "",
        "M",
        "tX",
        "message-",
        "0000512",
        "0004096",
        "absent",
        "\u{130}",
        "i\u{307}.TxT",
        "\u{6587}\u{4ef6}",
        "000001/",
    ] {
        for limit in [0, 1, 20, 512, 513, usize::MAX] {
            let expected: Vec<_> = full.matching_files(query).take(limit).cloned().collect();
            assert_eq!(
                index.search(query, limit).unwrap(),
                expected,
                "{query}: {limit}"
            );
        }
    }
}

#[test]
fn selective_queries_skip_blocks_and_reuse_filter_pages() {
    let fixture = TestFile::create("selective", 65_537);
    let mut index = fixture.open();
    assert_eq!(index.decoded_blocks, 0);
    assert_eq!(index.search("message-0065536", 1).unwrap().len(), 1);
    assert!(
        index.decoded_blocks < 8,
        "read {} blocks",
        index.decoded_blocks
    );
    let reads = index.loaded_pages;
    let before = index.decoded_blocks;
    assert!(index.search("absent", usize::MAX).unwrap().is_empty());
    assert_eq!(index.decoded_blocks, before);
    assert_eq!(index.loaded_pages, reads);
    assert_eq!(index.search("", 20).unwrap().len(), 20);
    assert_eq!(index.decoded_blocks, before + 1);
}

#[test]
fn empty_snapshot_and_binary_only_paths_round_trip() {
    let fixture = TestFile::create("empty", 0);
    let mut index = fixture.open();
    assert_eq!(index.file_count(), 0);
    assert!(index.search("", usize::MAX).unwrap().is_empty());
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    let mut writer = FileIndexWriter::open(&mut guard).unwrap();
    let files: Vec<_> = ["a\nb", "a\tb\r", "z/\u{6587}", "z/\u{6588}"]
        .iter()
        .map(|value| IndexedFile {
            relative_path: PathId::from_user_path(value),
            size_bytes: 1,
            modified_unix_seconds: 2,
        })
        .collect();
    writer.replace_all(files);
    writer.save().unwrap();
    assert_eq!(fixture.open().search("", 20).unwrap(), writer.all_files());
    assert_eq!(index.file_count(), 0);
}

#[test]
fn corrupt_blocks_filters_and_directory_never_turn_into_silent_misses() {
    let fixture = TestFile::create("damaged", 1200);
    let good = std::fs::read(&fixture.0).unwrap();
    let records = usize::try_from(journal::BASE).unwrap() + 3 * FILTER_BYTES;
    for offset in [
        0,
        7,
        usize::try_from(journal::BASE).unwrap() + 1,
        records + 3,
        good.len() - 18,
        good.len() - 1,
    ] {
        let mut bad = good.clone();
        bad[offset] ^= 1;
        std::fs::write(&fixture.0, bad).unwrap();
        let result = BinaryIndex::open(&fixture.0)
            .and_then(|maybe| maybe.ok_or_else(invalid)?.search("message", usize::MAX));
        assert!(result.is_err(), "accepted byte change at {offset}");
        assert!(
            FileIndexStore::open(&fixture.0).is_err(),
            "full read accepted {offset}"
        );
    }
    for n in [8, 10, 16, good.len() - 1] {
        std::fs::write(&fixture.0, &good[..n]).unwrap();
        assert!(BinaryIndex::open(&fixture.0).is_err());
    }
}

#[test]
fn unicode_version_mismatch_disables_skipping_and_preserves_legacy_names() {
    let fixture = TestFile::create("unicode-version", 1025);
    let mut bytes = std::fs::read(&fixture.0).unwrap();
    let end = bytes.len() - 16;
    let size = word(&mut &bytes[end..]).unwrap() as usize;
    bytes[end - size] ^= 1;
    let crc = crc32fast::hash(&bytes[end - size..end]);
    bytes[end + 4..end + 8].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&fixture.0, bytes).unwrap();
    {
        let mut index = fixture.open();
        assert!(!index.compatible_unicode);
        assert!(index.search("absent", 20).unwrap().is_empty());
        assert_eq!(index.decoded_blocks, 3);
        assert!(index.first.is_some());
    }
    std::fs::write(&fixture.0, b"AIFSBIN-project.txt\n").unwrap();
    assert!(BinaryIndex::open(&fixture.0).unwrap().is_none());
    assert_eq!(FileIndexStore::open(&fixture.0).unwrap().file_count(), 1);
}

#[test]
fn length_and_integer_decoding_reject_overflow_before_allocation() {
    let mut bytes = &[255; 11][..];
    assert!(integer(&mut bytes).is_err());
    let mut bytes = &[128][..];
    assert!(integer(&mut bytes).is_err());
    let mut bytes = &[255, 255, 255, 255][..];
    assert!(string(&mut bytes).is_err());
}

fn file_name(i: usize) -> String {
    format!("{:06}/Message-{i:07}-\u{6587}\u{4ef6}\u{130}.txt", i / 1000)
}

#[test]
fn journal_merges_cross_block_changes_and_keeps_old_readers_stable() {
    let fixture = TestFile::create("change", 4097);
    let root = fixture.0.parent().unwrap();
    let mut old = fixture.open();
    let before = std::fs::read(&fixture.0).unwrap();
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    std::fs::create_dir(root.join("000004")).unwrap();
    std::fs::write(root.join(file_name(4096)), b"new").unwrap();
    std::fs::write(root.join("!first"), b"abcde").unwrap();
    let paths = [
        "!first".into(),
        file_name(0),
        file_name(511),
        file_name(512),
        file_name(4096),
        file_name(4096),
        "absent".into(),
    ];
    let summary = guard.refresh_paths(&paths, &[]).unwrap();
    assert_eq!(
        (
            summary.added,
            summary.removed,
            summary.updated,
            summary.unchanged
        ),
        (1, 3, 1, 1)
    );
    let after = std::fs::read(&fixture.0).unwrap();
    let base = usize::try_from(journal::BASE).unwrap();
    assert_eq!(&before[base..], &after[base..before.len()]);
    assert!((1..512).contains(&(after.len() - before.len())));
    let mut new = fixture.open();
    assert_eq!(new.file_count(), 4095);
    assert_eq!(
        new.total_size_bytes(),
        old.total_size_bytes() + 5 + 3 - 1 - 512 - 513 - 4097
    );
    assert_eq!(
        old.search("", 1).unwrap()[0].relative_path.as_normalized(),
        file_name(0)
    );
    assert_eq!(old.search("0004096", 1).unwrap()[0].size_bytes, 4097);
    assert_eq!(new.search("0004096", 1).unwrap()[0].size_bytes, 3);
    assert_eq!(
        new.search("", 1).unwrap()[0].relative_path.as_normalized(),
        "!first"
    );
    let all = FileIndexStore::open(&fixture.0).unwrap();
    for limit in [0, 1, 511, 512, 4097, usize::MAX] {
        for query in ["", "message", "!first", "0000512", "\u{130}"] {
            assert_eq!(
                new.search(query, limit).unwrap(),
                all.matching_files(query)
                    .take(limit)
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
    }
    assert_eq!(guard.refresh_paths(&paths, &[]).unwrap().unchanged, 6);
    assert_eq!(std::fs::read(&fixture.0).unwrap(), after);
    std::fs::rename(root.join("!first"), root.join("zzz")).unwrap();
    let summary = guard
        .refresh_paths(&["!first".into(), "zzz".into()], &[])
        .unwrap();
    assert_eq!((summary.added, summary.removed), (1, 1));
    assert_eq!(new.search("!first", 1).unwrap().len(), 1);
    assert_eq!(fixture.open().search("zzz", 1).unwrap().len(), 1);
    assert_eq!(fixture.open().search("!first", 1).unwrap().len(), 0);
}

#[test]
fn journal_ignores_unpublished_bytes_and_torn_slot_but_rejects_bad_payload() {
    let fixture = TestFile::create("partial", 0);
    let root = fixture.0.parent().unwrap();
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    for path in ["a", "b"] {
        std::fs::write(root.join(path), path).unwrap();
        guard.refresh_paths(&[path.into()], &[]).unwrap();
    }
    let mut saved = std::fs::read(&fixture.0).unwrap();
    let newest = fixture.open().snapshot_stamp();
    assert_eq!(fixture.open().file_count(), 2);
    let mut tail = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.0)
        .unwrap();
    tail.write_all(b"uncommitted").unwrap();
    drop(tail);
    assert_eq!(fixture.open().file_count(), 2);
    let mut torn = saved.clone();
    torn[4096..4103].fill(0xff);
    std::fs::write(&fixture.0, torn).unwrap();
    let mut fallback = fixture.open();
    assert!(!fallback.contains_snapshot(newest).unwrap());
    assert_eq!(fallback.file_count(), 1);
    assert_eq!(fallback.search("a", 1).unwrap().len(), 1);
    assert!(fallback.search("b", 1).unwrap().is_empty());
    *saved.last_mut().unwrap() ^= 1;
    std::fs::write(&fixture.0, saved).unwrap();
    assert!(BinaryIndex::open(&fixture.0).is_err());
    assert!(guard.refresh_paths(&["b".into()], &[]).is_err());
}

#[test]
fn journal_migrates_original_page02_only_on_first_changed_batch() {
    let fixture = TestFile::create("legacy", 1100);
    let base = usize::try_from(journal::BASE).unwrap();
    let bytes = std::fs::read(&fixture.0).unwrap();
    let mut legacy = MAGIC.to_vec();
    legacy.extend_from_slice(&bytes[base..]);
    std::fs::write(&fixture.0, &legacy).unwrap();
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    assert_eq!(fixture.open().search("0001099", 1).unwrap().len(), 1);
    assert_eq!(
        guard
            .refresh_paths(&["absent".into()], &[])
            .unwrap()
            .unchanged,
        1
    );
    assert_eq!(std::fs::read(&fixture.0).unwrap(), legacy);
    assert_eq!(
        guard
            .refresh_paths(&[file_name(1000)], &[])
            .unwrap()
            .removed,
        1
    );
    assert!(std::fs::read(&fixture.0).unwrap().starts_with(JOURNALED));
    assert_eq!(fixture.open().file_count(), 1099);
    assert!(fixture.open().search("0001000", 1).unwrap().is_empty());
    assert_eq!(fixture.open().search("0001099", 1).unwrap().len(), 1);
}

#[test]
fn journal_concurrent_readers_never_mix_committed_batches() {
    let fixture = TestFile::create("concurrent", 0);
    let root = fixture.0.parent().unwrap();
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let paths = ["one".to_owned(), "two".to_owned()];
            gate.wait();
            for n in 1..=48 {
                for path in &paths {
                    std::fs::write(root.join(path), vec![0; n]).unwrap();
                }
                guard.refresh_paths(&paths, &[]).unwrap();
            }
        });
        gate.wait();
        let mut rounds = 0;
        while !writer.is_finished() || rounds < 10 {
            let mut view = fixture.open();
            let files = view.search("", 10).unwrap();
            assert_eq!(view.file_count(), files.len());
            if !files.is_empty() {
                assert_eq!(files.len(), 2);
                assert_eq!(files[0].size_bytes, files[1].size_bytes);
                assert_eq!(view.total_size_bytes(), files[0].size_bytes * 2);
            }
            rounds += 1;
            std::thread::yield_now();
        }
        writer.join().unwrap();
    });
    assert_eq!(fixture.open().total_size_bytes(), 96);
}

#[test]
fn journal_compaction_keeps_last_changes_and_original_policy() {
    let fixture = TestFile::create("compact", 5000);
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    for start in (0..4096).step_by(1024) {
        let paths: Vec<_> = (start..start + 1024).map(file_name).collect();
        assert_eq!(guard.refresh_paths(&paths, &[]).unwrap().removed, 1024);
    }
    let mut previous = fixture.open();
    assert_eq!(previous.file_count(), 904);
    assert!(previous.journal.totals().is_some());
    guard.refresh_paths(&[file_name(4096)], &[]).unwrap();
    let mut next = fixture.open();
    assert!(next.journal.totals().is_none());
    assert_eq!(next.file_count(), 903);
    assert_eq!(next.policy, previous.policy);
    assert_eq!(next.root, previous.root);
    assert_eq!(previous.search("0004096", 1).unwrap().len(), 1);
    assert!(next.search("0004096", 1).unwrap().is_empty());
    assert_eq!(
        next.search("", 1).unwrap()[0].relative_path.as_normalized(),
        file_name(4097)
    );
}

#[test]
fn direct_children_seek_past_large_subtrees_without_losing_adjacent_names() {
    let fixture = TestFile::create("children-seek", 0);
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    let mut writer = FileIndexWriter::open(&mut guard).unwrap();
    let record = |path: &str| IndexedFile {
        relative_path: PathId::from_user_path(path),
        size_bytes: 3,
        modified_unix_seconds: 7,
    };
    let mut files = vec![
        record("!first"),
        record("a/b.txt"),
        record("a/b/c.txt"),
        record("a/b/c0"),
        record("a/b/c00"),
        record("a/b/\u{6587}"),
        record("a/b0/other"),
        record("a0"),
    ];
    for i in 0..32_768 {
        files.push(record(&format!("a/aa/{i:05}")));
        files.push(record(&format!("a/b/c/deeper/{i:05}")));
    }
    writer.replace_all(files);
    writer.save().unwrap();
    let mut index = fixture.open();
    assert_eq!(
        index.direct_children("a/b", 4).unwrap(),
        [
            record("a/b/c.txt"),
            record("a/b/c0"),
            record("a/b/c00"),
            record("a/b/\u{6587}"),
        ]
    );
    assert!(index.decoded_blocks < 24, "{}", index.decoded_blocks);
    let before = index.decoded_blocks;
    assert_eq!(
        index.direct_children("", 2).unwrap(),
        [record("!first"), record("a0")]
    );
    assert!(index.decoded_blocks - before < 16);
    assert_eq!(index.loaded_pages, 0);
    assert!(index.direct_children("a/b/c", 0).unwrap().is_empty());
    assert!(index.direct_children("a/b/c/deep", 0).unwrap().is_empty());
    assert_eq!(
        index.direct_children("a/b", 3).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn direct_children_apply_the_committed_journal_before_counting_the_limit() {
    let fixture = TestFile::create("children-overlay", 1100);
    let root = fixture.0.parent().unwrap();
    let mut old = fixture.open();
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    std::fs::create_dir_all(root.join("000000/nested")).unwrap();
    let added = ["000000/!new", "000000/zlast", "000000/nested/file", "root"];
    for path in added {
        std::fs::write(root.join(path), "added").unwrap();
    }
    std::fs::write(root.join(file_name(512)), "update").unwrap();
    let mut paths = added.map(String::from).to_vec();
    paths.extend([file_name(0), file_name(511), file_name(512)]);
    guard.refresh_paths(&paths, &[]).unwrap();
    let mut index = fixture.open();
    assert!(index.journal.totals().is_some());
    let full = FileIndexStore::open(&fixture.0).unwrap();
    for (directory, count) in [
        ("", 1),
        ("000000", 1000),
        ("000000/nested", 1),
        ("000001", 100),
    ] {
        let expected: Vec<_> = full
            .iter_files()
            .filter(|file| {
                let path = file.relative_path.as_normalized();
                path.rsplit_once('/').map_or("", |(parent, _)| parent) == directory
            })
            .cloned()
            .collect();
        assert_eq!(expected.len(), count);
        assert_eq!(index.direct_children(directory, count).unwrap(), expected);
        assert_eq!(
            index
                .direct_children(directory, count - 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(old.direct_children("", 0).unwrap().is_empty());
    assert_eq!(
        old.direct_children("000000", 1000).unwrap()[0].size_bytes,
        1
    );
}

#[test]
fn direct_children_allow_empty_bases_and_journal_only_directories() {
    let fixture = TestFile::create("children-empty", 0);
    let root = fixture.0.parent().unwrap();
    assert!(fixture.open().direct_children("", 0).unwrap().is_empty());
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::write(root.join("dir/file"), "abc").unwrap();
    guard.refresh_paths(&["dir/file".into()], &[]).unwrap();
    let mut index = fixture.open();
    assert!(index.direct_children("", 0).unwrap().is_empty());
    assert_eq!(index.direct_children("dir", 1).unwrap()[0].size_bytes, 3);
    assert_eq!(
        index.direct_children("dir", 0).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    std::fs::remove_file(root.join("dir/file")).unwrap();
    guard.refresh_paths(&["dir/file".into()], &[]).unwrap();
    assert!(fixture.open().direct_children("dir", 0).unwrap().is_empty());
}

#[test]
fn direct_children_stop_at_the_limit_and_bound_wide_directory_reads() {
    let fixture = TestFile::create("children-wide", 0);
    let mut guard = IndexWriterGuard::acquire(&fixture.0).unwrap();
    let mut writer = FileIndexWriter::open(&mut guard).unwrap();
    writer.replace_all(
        (0..257 * BLOCK_ROWS)
            .map(|n| IndexedFile {
                relative_path: PathId::from_user_path(&format!("{n:06}")),
                size_bytes: 0,
                modified_unix_seconds: 0,
            })
            .collect(),
    );
    writer.save().unwrap();
    let mut index = fixture.open();
    index.blocks[1].checksum ^= 1;
    assert_eq!(
        index
            .direct_children("", BLOCK_ROWS - 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(index.decoded_blocks, 1);
    assert_eq!(
        index.direct_children("", BLOCK_ROWS).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    index.blocks[1].checksum ^= 1;
    let before = index.decoded_blocks;
    assert_eq!(
        index.direct_children("", usize::MAX).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(index.decoded_blocks - before, 256);
}
