use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use ai_file_search_indexer::{BinaryIndex, FileIndexWriter, IndexArtifacts, ScanOptions};
use ai_file_search_platform::usn::{Record, identity};

use super::*;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "aifs-cursor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }

    fn scope(&self) -> AutoScope {
        AutoScope {
            root: self.0.clone(),
            policy: ScanOptions::default(),
        }
    }

    fn index(&self) -> IndexWriterGuard {
        let mut guard = IndexWriterGuard::acquire(&self.0.join("index.bin")).unwrap();
        let mut writer = FileIndexWriter::new(&mut guard);
        writer.use_binary_format();
        writer.set_root_path(&self.0);
        writer.set_scan_policy(ScanOptions::default());
        writer.save().unwrap();
        guard
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn rejects_discontinuous_journals_before_applying_records() {
    let fixture = Fixture::new();
    let guard = fixture.index();
    let scope = || Scope::capture(&fixture.scope(), guard.index_path(), &[]).unwrap();
    let state = State {
        id: 8,
        first: 10,
        next: 100,
    };
    let header = Header::capture(scope(), state).unwrap();
    assert!(header.validate(&scope(), state).is_ok());
    assert!(!needs_rotation(state, state));
    assert!(needs_rotation(
        state,
        State {
            next: 100 + 8 * 1024 * 1024,
            ..state
        }
    ));
    for current in [
        State { id: 9, ..state },
        State {
            first: 101,
            next: 102,
            ..state
        },
        State { next: 90, ..state },
    ] {
        assert!(needs_rotation(state, current));
        assert!(matches!(
            header.validate(&scope(), current),
            Err("journal discontinuity")
        ));
    }
}

fn change(parent: u64, name: &[u16]) -> Record<'_> {
    Record {
        parent,
        file: 100,
        directory: false,
        reason: 1,
        name,
    }
}

#[test]
fn named_rename_replays_both_endpoints_and_ignores_out_of_scope_names() {
    let fixture = Fixture::new();
    let guard = fixture.index();
    let directories = HashMap::from([(1, ""), (2, "nested")]);
    let mut changes = Changes::default();
    changes.visit(&directories, change(999, &[0xd800])).unwrap();
    for (parent, path) in [(2, "old"), (1, "new"), (1, "new")] {
        let name = path.encode_utf16().collect::<Vec<_>>();
        changes.visit(&directories, change(parent, &name)).unwrap();
    }
    let index = guard.index_path();
    assert_eq!(
        changes
            .finish(
                &directories,
                &mut BinaryIndex::open(index).unwrap().unwrap(),
                &fixture.0,
                &IndexArtifacts::resolve(index, &[]).unwrap()
            )
            .unwrap(),
        ["nested/old", "new"]
    );
}

#[test]
fn rejects_topology_changes_untrusted_names_and_excessive_path_batches() {
    let directories = HashMap::from([(1, "")]);
    for record in [
        Record {
            file: 1,
            ..change(999, &[])
        },
        Record {
            directory: true,
            ..change(1, &[])
        },
        Record {
            reason: 0x10000,
            ..change(1, &[])
        },
        change(1, &[0xd800]),
        change(1, &[47]),
        change(1, &[46, 46]),
    ] {
        assert!(Changes::default().visit(&directories, record).is_err());
    }
    let mut changes = Changes::default();
    for i in 0..=MAX_PATHS {
        let name = i.to_string().encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            changes.visit(&directories, change(1, &name)).is_ok(),
            i < MAX_PATHS
        );
    }
}

#[test]
fn redacted_record_compares_only_direct_children_even_if_sibling_changed() {
    let fixture = Fixture::new();
    let guard = fixture.index();
    let sub = fixture.0.join("child");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("added"), "data").unwrap();
    fs::write(fixture.0.join("outside"), "other").unwrap();
    let id = identity(&sub).unwrap().id;
    let directories = HashMap::from([(id, "child")]);
    let mut changes = Changes::default();
    changes.visit(&directories, change(id, &[])).unwrap();
    let index = guard.index_path();
    assert_eq!(
        changes
            .finish(
                &directories,
                &mut BinaryIndex::open(index).unwrap().unwrap(),
                &fixture.0,
                &IndexArtifacts::resolve(index, &[]).unwrap()
            )
            .unwrap(),
        ["child/added"]
    );
}
