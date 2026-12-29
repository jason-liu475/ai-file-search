use super::*;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::System::Ioctl::{
    USN_REASON_CLOSE, USN_REASON_DATA_EXTEND, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
};

fn record(usn: i64, reason: u32, attributes: u32, name: &[u16]) -> Vec<u64> {
    // Build V2 wire bytes independently of the native structure used by the decoder.
    let length = (60 + size_of_val(name)).next_multiple_of(8);
    let mut bytes = vec![0_u8; length];
    bytes[..4].copy_from_slice(&u32::try_from(length).unwrap().to_le_bytes());
    bytes[4..6].copy_from_slice(&2_u16.to_le_bytes());
    bytes[8..16].copy_from_slice(&0xbeef_0000_0000_1234_u64.to_le_bytes());
    bytes[16..24].copy_from_slice(&0x1000_0000_0001_u64.to_le_bytes());
    bytes[24..32].copy_from_slice(&usn.to_le_bytes());
    bytes[40..44].copy_from_slice(&reason.to_le_bytes());
    bytes[52..56].copy_from_slice(&attributes.to_le_bytes());
    bytes[56..58].copy_from_slice(&u16::try_from(size_of_val(name)).unwrap().to_le_bytes());
    bytes[58..60].copy_from_slice(&60_u16.to_le_bytes());
    for (unit, dest) in name.iter().zip(bytes[60..].chunks_exact_mut(2)) {
        dest.copy_from_slice(&unit.to_le_bytes());
    }
    bytes
        .chunks_exact(8)
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

#[test]
fn fixed_window_preserves_ids_raw_names_and_all_reasons() {
    let name = [0x6587, 0xd800, 0x61];
    let reasons = [
        USN_REASON_RENAME_OLD_NAME,
        USN_REASON_RENAME_NEW_NAME,
        USN_REASON_HARD_LINK_CHANGE,
        USN_REASON_FILE_DELETE | USN_REASON_CLOSE,
        USN_REASON_CLOSE,
    ];
    let mut page = vec![800];
    for (usn, reason) in (80..).step_by(80).zip(reasons) {
        page.extend(record(usn, reason, FILE_ATTRIBUTE_DIRECTORY, &name));
    }
    page.extend(record(480, USN_REASON_FILE_CREATE, 0, &[65]));
    let mut seen = Vec::new();
    let next = records::parse(&page, 80, 480, false, &mut |item| {
        assert_eq!(item.file, 0xbeef_0000_0000_1234);
        assert_eq!(item.parent, 0x1000_0000_0001);
        assert!(item.directory);
        assert_eq!(item.name, name);
        seen.push(item.reason);
        Ok(())
    })
    .unwrap();
    assert_eq!(next, 800);
    assert_eq!(seen, reasons);
}

#[test]
fn only_unprivileged_reads_allow_a_well_formed_nameless_record() {
    let mut page = vec![240];
    page.extend(record(
        80,
        USN_REASON_RENAME_OLD_NAME,
        FILE_ATTRIBUTE_DIRECTORY,
        &[],
    ));
    assert!(records::parse(&page, 80, 240, false, &mut |_| Ok(())).is_err());
    let mut seen = 0;
    records::parse(&page, 80, 240, true, &mut |item| {
        assert!(item.name.is_empty());
        assert_eq!(item.file, 0xbeef_0000_0000_1234);
        assert_eq!(item.parent, 0x1000_0000_0001);
        assert_eq!(item.reason, USN_REASON_RENAME_OLD_NAME);
        assert!(item.directory);
        seen += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, 1);
    for offset in [0, 58, 61, 64] {
        let mut broken = page.clone();
        broken[8] = offset << 16;
        assert!(records::parse(&broken, 80, 240, true, &mut |_| Ok(())).is_err());
    }
    page[1] = (2 << 32) | 0x48;
    page.push(0);
    assert!(records::parse(&page, 80, 240, true, &mut |_| Ok(())).is_err());
}

#[test]
fn rejects_truncation_invalid_versions_lengths_names_and_order() {
    let reject = |page: &[u64]| {
        for redacted in [false, true] {
            assert!(records::parse(page, 80, 240, redacted, &mut |_| Ok(())).is_err());
        }
    };
    let mut page = vec![240];
    page.extend(record(80, USN_REASON_CLOSE, 0, &[65]));
    for length in 0..page.len() {
        reject(&page[..length]);
    }
    for (index, value) in [
        (0, 0),
        (0, 80),
        (0, u64::MAX), // continuation
        (1, 2 << 32),
        (1, (2 << 32) | 63),
        (1, (2 << 32) | 0x48),
        (1, (3 << 32) | 64),
        (1, (1 << 48) | (2 << 32) | 64),
        (4, 72),
        (4, 240),
        (4, u64::MAX), // record USN
        (6, 0),        // reason
        (8, 1 | (60 << 16)),
        (8, 6 | (60 << 16)),
        (8, 2 | (58 << 16)),
        (8, 2 | (61 << 16)),
        (8, 2 | (60 << 16)), // NUL
    ] {
        let mut broken = page.clone();
        broken[index] = value;
        reject(&broken);
    }
    page.extend(record(80, USN_REASON_CLOSE, 0, &[66]));
    reject(&page);
    page[12] = 160;
    page.push(0);
    reject(&page);
}

#[test]
fn page_loop_stops_at_the_snapshot_and_rejects_bad_native_lengths() {
    let mut calls = 0;
    let mut seen = Vec::new();
    let cursor = read_pages(
        80,
        240,
        false,
        |pos, buffer| {
            calls += 1;
            assert_eq!(pos, calls * 80);
            let mut page = vec![if pos == 80 { 160 } else { 320 }];
            page.extend(record(
                pos,
                USN_REASON_CLOSE,
                0,
                &[u16::try_from(pos).unwrap()],
            ));
            if pos == 160 {
                page.extend(record(240, USN_REASON_CLOSE, 0, &[240]));
            }
            buffer[..page.len()].copy_from_slice(&page);
            Ok(size_of_val(page.as_slice()))
        },
        |item| {
            seen.push(item.name[0]);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!((calls, cursor), (2, 320));
    assert_eq!(seen, [80, 160]);
    for size in [0, 7, 73, PAGE_BYTES + 8, usize::MAX] {
        assert!(read_pages(80, 160, false, |_, _| Ok(size), |_| Ok(())).is_err());
    }
}

#[test]
fn both_byte_and_call_limits_stop_the_reader() {
    let template = record(0, USN_REASON_CLOSE, 0, &[65]);
    for fill in [false, true] {
        let mut calls = 0;
        let mut total = 0;
        let result = read_pages(
            0,
            i64::MAX,
            false,
            |start, buffer| {
                calls += 1;
                assert!(size_of_val(buffer) <= MAX_BYTES - total);
                let count = if fill {
                    (buffer.len() - 1) / template.len()
                } else {
                    1
                };
                let mut next = start.cast_unsigned();
                for slot in buffer[1..].chunks_exact_mut(template.len()).take(count) {
                    slot.copy_from_slice(&template);
                    slot[3] = next;
                    next += 64;
                }
                buffer[0] = next;
                let bytes = 8 + count * 64;
                total += bytes;
                Ok(bytes)
            },
            |_| Ok(()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        if fill {
            assert!(MAX_BYTES - total < 72);
            assert!(calls < MAX_READS);
        } else {
            assert_eq!(calls, MAX_READS);
        }
    }
}

#[test]
fn propagates_visitor_error_without_more_callbacks() {
    let mut page = vec![240];
    for usn in [80, 160] {
        page.extend(record(usn, USN_REASON_CLOSE, 0, &[65]));
    }
    let mut calls = 0;
    let error = records::parse(&page, 80, 240, false, &mut |_| {
        calls += 1;
        Err(io::ErrorKind::Interrupted.into())
    })
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn rejects_unreadable_windows_replacements_and_unsupported_states() {
    let mut data = USN_JOURNAL_DATA_V2 {
        UsnJournalID: 42,
        FirstUsn: 32,
        LowestValidUsn: 64,
        NextUsn: 128,
        MaxUsn: i64::MAX,
        MinSupportedMajorVersion: 2,
        MaxSupportedMajorVersion: 4,
        ..Default::default()
    };
    let size = size_of_val(&data);
    let state = State::parse(&data, size).unwrap();
    assert_eq!(state.first, 64);
    state.check(42, 64, 128).unwrap();
    state.check(42, 128, 128).unwrap();
    assert!(state.check(43, 64, 128).is_err());
    assert!(state.check(42, 32, 128).is_err());
    assert!(state.check(42, 96, 64).is_err());
    assert!(state.check(42, 64, 136).is_err());
    data.FirstUsn = 96;
    assert!(
        State::parse(&data, size)
            .unwrap()
            .check(42, 64, 128)
            .is_err()
    );
    assert!(State::parse(&data, size - 1).is_err());
    for invalid in [
        USN_JOURNAL_DATA_V2 {
            LowestValidUsn: -1,
            ..data
        },
        USN_JOURNAL_DATA_V2 {
            FirstUsn: -1,
            ..data
        },
        USN_JOURNAL_DATA_V2 {
            NextUsn: 64,
            ..data
        },
        USN_JOURNAL_DATA_V2 { MaxUsn: 64, ..data },
        USN_JOURNAL_DATA_V2 {
            MinSupportedMajorVersion: 3,
            ..data
        },
        USN_JOURNAL_DATA_V2 {
            MaxSupportedMajorVersion: 1,
            ..data
        },
        USN_JOURNAL_DATA_V2 { Flags: 1, ..data },
    ] {
        assert!(State::parse(&invalid, size).is_err());
    }
}

#[test]
fn only_local_drive_syntax_is_accepted_before_opening() {
    assert_eq!(
        drive_root(Path::new(r"\\?\C:\root")).unwrap(),
        drive_root(Path::new(r"C:\root")).unwrap()
    );
    for path in [
        r"\\host\share",
        r"\\?\UNC\host\share",
        r"\\.\C:",
        r"C:relative",
        r"\root",
    ] {
        assert!(drive_root(Path::new(path)).is_err());
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "aifs-usn-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_file_directory_and_link_identity() -> io::Result<()> {
    let root = TestDir::new()?;
    let parent = identity(&root.0)?;
    let file = root.0.join("file");
    let alias = root.0.join("alias");
    fs::write(&file, b"123")?;
    let first = identity(&file)?;
    assert_eq!(first.size, 3);
    assert_eq!(first.modified, fs::metadata(&file)?.last_write_time());
    assert_eq!(first.volume, parent.volume);
    assert_ne!(first.id, parent.id);
    assert_eq!(first.links, 1);
    fs::hard_link(&file, &alias)?;
    assert_eq!(identity(&alias)?, Identity { links: 2, ..first });
    assert!(Journal::open(&file).is_err());
    let canonical = root.0.canonicalize()?;
    let (dir, _) = open_entry(&canonical)?;
    let guid = volume_root(&drive_root(&canonical)?, &dir)?;
    verify_ntfs(&guid, parent.volume)?;
    assert!(verify_ntfs(&guid, !parent.volume).is_err());
    Ok(())
}

#[test]
#[ignore = "requires an active local NTFS journal"]
fn native_journal_query_metadata() -> io::Result<()> {
    // Querying metadata on a volume root is possible even when this account
    // may not open a volume for reading. This test never requests any records.
    let root = TestDir::new()?;
    let drive = drive_root(&root.0)?;
    let (dir, info) = open_entry(&root.0)?;
    let guid = volume_root(&drive, &dir)?;
    verify_ntfs(&guid, info.dwVolumeSerialNumber)?;
    let (volume_root, _) = open_entry(Path::new(&OsString::from_wide(&guid[..49])))?;
    let journal = Journal(volume_root, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL);
    assert!(journal.redacted());
    let state = journal.state()?;
    state.check(state.id, state.first, state.next)?;
    journal.read(state.id, state.next, state.next, |_| panic!("empty window"))?;
    assert!(
        journal
            .read(!state.id, state.next, state.next, |_| Ok(()))
            .is_err()
    );
    Ok(())
}

#[test]
#[ignore = "requires an active local NTFS journal with a supported reader"]
fn native_journal_fixed_window() -> io::Result<()> {
    let root = TestDir::new()?;
    let outside = TestDir::new()?;
    let journal = Journal::open(&root.0).expect("open NTFS volume");
    let parent = identity(&root.0)?.id;
    let other_parent = identity(&outside.0)?.id;
    let start = journal.state().expect("query initial USN state");
    let sub = root.0.join("sub");
    fs::create_dir(&sub)?;
    let child = identity(&sub)?.id;
    assert_ne!(parent, child);
    let old = root.0.join("old");
    let new = sub.join("new");
    fs::write(&old, b"first")?;
    let file = identity(&old)?.id;
    // A different directory on the same volume must not interrupt replay.
    let other = outside.0.join("unrelated");
    fs::write(&other, b"other")?;
    let other_file = identity(&other)?.id;
    // Two V2 records per move, even without names. This file alone must span pages.
    let round_trips = PAGE_BYTES / (4 * 64);
    for _ in 0..round_trips {
        fs::rename(&old, &new)?;
        fs::rename(&new, &old)?;
    }
    fs::rename(&old, &new)?;
    assert_eq!(identity(&new)?.id, file);
    let end = journal.state().expect("query USN state after rename");
    fs::remove_file(&new)?;

    let mut reasons = 0;
    let mut current = parent;
    let mut pending = false;
    let mut moves = 0;
    let mut saw_dir = false;
    let mut saw_other = false;
    journal
        .read(start.id, start.next, end.next, |item| {
            if item.file == other_file {
                assert!(item.parent == other_parent);
                assert_eq!(item.name.is_empty(), journal.redacted());
                saw_other = true;
            }
            if item.file == child && item.reason & USN_REASON_FILE_CREATE != 0 {
                assert!(item.directory && item.parent == parent);
                saw_dir = true;
            }
            if item.file == file {
                assert!(!item.directory);
                if item.reason & USN_REASON_RENAME_OLD_NAME != 0 {
                    assert!(!pending);
                    pending = true;
                }
                // A close can repeat the new-name reason without another move.
                if pending && item.reason & USN_REASON_RENAME_NEW_NAME != 0 {
                    current = if current == parent { child } else { parent };
                    pending = false;
                    moves += 1;
                }
                assert!(
                    item.parent == current,
                    "incorrect parent at move {moves} (reason {:#x})",
                    item.reason
                );
                if journal.redacted() {
                    assert!(item.name.is_empty());
                } else {
                    let expected = if item.parent == parent { "old" } else { "new" };
                    assert!(item.name.iter().copied().eq(expected.encode_utf16()));
                }
                reasons |= item.reason;
            }
            Ok(())
        })
        .expect("read USN window through rename");
    assert!(saw_dir);
    assert!(saw_other);
    assert!(!pending);
    assert_eq!(moves, round_trips * 2 + 1);
    assert!(current == child);
    let expected = USN_REASON_FILE_CREATE
        | USN_REASON_DATA_EXTEND
        | USN_REASON_CLOSE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME;
    assert_eq!(reasons & expected, expected);
    assert_eq!(reasons & USN_REASON_FILE_DELETE, 0);
    let mut deleted = false;
    journal
        .read(end.id, end.next, journal.state()?.next, |item| {
            deleted |= item.parent == child
                && item.file == file
                && item.reason & USN_REASON_FILE_DELETE != 0;
            Ok(())
        })
        .expect("read USN window through deletion");
    assert!(deleted);
    assert!(
        journal
            .read(!start.id, start.next, end.next, |_| Ok(()))
            .is_err()
    );
    Ok(())
}
