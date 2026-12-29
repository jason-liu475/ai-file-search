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
    let records = MAGIC.len() + 3 * FILTER_BYTES;
    for offset in [
        0,
        7,
        MAGIC.len() + 1,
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
