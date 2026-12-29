//! Restrict volume-wide records by parent file reference *before* decoding
//! names. For redacted records compare only that parent's direct children.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::UNIX_EPOCH;

use ai_file_search_indexer::{BinaryIndex, IndexArtifacts};
use ai_file_search_platform::usn::{Record, identity};

use super::{Failure, MAX_PATHS};

const MAX_PARENTS: usize = 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: usize = 1024 * 1024;
const HARD_LINK: u32 = 0x0001_0000;
const REPARSE: u32 = 0x0010_0000;

#[derive(Default)]
pub(super) struct Changes {
    paths: BTreeSet<String>,
    parents: BTreeSet<u64>,
    bytes: usize,
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

impl Changes {
    fn add(&mut self, path: String) -> Result<(), Failure> {
        let len = path.len();
        if self.paths.insert(path) {
            self.bytes += len;
        }
        if self.paths.len() > MAX_PATHS || self.bytes > MAX_BYTES {
            return Err("path budget exceeded");
        }
        Ok(())
    }

    pub fn visit(
        &mut self,
        directories: &HashMap<u64, &str>,
        record: Record<'_>,
    ) -> Result<(), Failure> {
        let Some(&parent) = directories.get(&record.parent) else {
            if directories.contains_key(&record.file) {
                return Err("directory identity changed");
            }
            return Ok(());
        };
        if record.directory || directories.contains_key(&record.file) {
            return Err("directory topology changed");
        }
        if record.reason & (HARD_LINK | REPARSE) != 0 {
            return Err("ambiguous link change");
        }
        if record.name.is_empty() {
            self.parents.insert(record.parent);
            if self.parents.len() > MAX_PARENTS {
                return Err("directory budget exceeded");
            }
            return Ok(());
        }
        let name = String::from_utf16(record.name).map_err(|_| "unsupported name")?;
        if name.contains(['/', '\\', ':', '\0']) || matches!(name.as_str(), "." | "..") {
            return Err("unsupported name");
        }
        self.add(join(parent, &name))
    }

    pub fn finish(
        mut self,
        directories: &HashMap<u64, &str>,
        index: &mut BinaryIndex,
        root: &Path,
        artifacts: &IndexArtifacts,
    ) -> Result<Vec<String>, Failure> {
        let mut budget = MAX_ENTRIES;
        for id in std::mem::take(&mut self.parents) {
            let relative = directories[&id];
            let directory = root.join(relative.replace('/', "\\"));
            if !identity(&directory).is_ok_and(|entry| entry.id == id)
                || std::fs::canonicalize(&directory).ok().as_ref() != Some(&directory)
            {
                return Err("parent changed");
            }
            let old = index
                .direct_children(relative, budget)
                .map_err(|_| "directory range unavailable")?;
            let mut previous = BTreeMap::new();
            for file in &old {
                previous.insert(
                    file.file_name(),
                    (file.size_bytes, file.modified_unix_seconds),
                );
            }
            let entries = std::fs::read_dir(&directory).map_err(|_| "directory unavailable")?;
            for entry in entries {
                budget = budget.checked_sub(1).ok_or("entry budget exceeded")?;
                let entry = entry.map_err(|_| "directory read failed")?;
                if !entry
                    .file_type()
                    .map_err(|_| "file type unavailable")?
                    .is_file()
                    || artifacts.excludes(&entry.path())
                {
                    continue;
                }
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "unsupported name")?;
                let meta = entry.metadata().map_err(|_| "file metadata unavailable")?;
                let modified = meta
                    .modified()
                    .map_err(|_| "file time unavailable")?
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |time| time.as_secs());
                if previous.remove(name.as_str()) != Some((meta.len(), modified)) {
                    self.add(join(relative, &name))?;
                }
            }
            for name in previous.keys() {
                self.add(join(relative, name))?;
            }
        }
        Ok(self.paths.into_iter().collect())
    }
}
