//! Two alternating commit slots point at a bounded append-only overlay.
//! Readers copy the committed overlay when opening a generation. Base records
//! and committed payload bytes are never changed under a live reader.
use std::collections::BTreeMap;
use std::fs::OpenOptions;

use super::{
    BLOCK_ROWS, BinaryIndex, File, IndexedFile, MAX_PATH, PathBuf, Read, Seek, SeekFrom, Write,
    decode_block, decode_path, integer, invalid, io, put_int, put_string, string,
};
use crate::{FileIndexWriter, IndexWriterGuard, RefreshSummary, Scanner};

const SLOT: u64 = 4096;
const SLOT_SIZE: usize = 48;
pub(super) const BASE: u64 = SLOT * 3;
const MAX_BYTES: usize = 512 * 1024;
const MAX_CHANGES: usize = 4096;

#[derive(Clone, Copy, Default)]
struct Commit {
    generation: u64,
    base_end: u64,
    bytes: usize,
    count: usize,
    total: u64,
    crc: u32,
}

impl Commit {
    fn encode(self) -> [u8; SLOT_SIZE] {
        let mut b = [0; SLOT_SIZE];
        for (chunk, n) in b.chunks_exact_mut(8).take(5).zip([
            self.generation,
            self.base_end,
            self.bytes as u64,
            self.count as u64,
            self.total,
        ]) {
            chunk.copy_from_slice(&n.to_le_bytes());
        }
        b[40..44].copy_from_slice(&self.crc.to_le_bytes());
        let crc = crc32fast::hash(&b[..44]);
        b[44..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(b: &[u8; SLOT_SIZE]) -> Option<Self> {
        if crc32fast::hash(&b[..44]).to_le_bytes() != b[44..] {
            return None;
        }
        let mut values = b
            .chunks_exact(8)
            .map(|chunk| u64::from_le_bytes(chunk.try_into().expect("eight bytes")));
        Some(Self {
            generation: values.next()?,
            base_end: values.next()?,
            bytes: usize::try_from(values.next()?).ok()?,
            count: usize::try_from(values.next()?).ok()?,
            total: values.next()?,
            crc: u32::from_le_bytes(b[40..44].try_into().ok()?),
        })
    }
}

pub(super) fn initialize(output: &mut (impl Write + Seek)) -> io::Result<()> {
    let base_end = output.stream_position()?;
    let initial = Commit {
        base_end,
        ..Commit::default()
    }
    .encode();
    for offset in [SLOT, SLOT * 2] {
        output.seek(SeekFrom::Start(offset))?;
        output.write_all(&initial)?;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Journal {
    commit: Commit,
    pub(super) changes: BTreeMap<String, Option<IndexedFile>>,
    entries: usize,
}

impl Journal {
    pub(super) fn open(file: &mut File, journaled: bool) -> io::Result<(u64, u64, Self)> {
        if !journaled {
            return Ok((
                super::MAGIC.len() as u64,
                file.metadata()?.len(),
                Self::default(),
            ));
        }
        let mut slots = [None, None];
        for (slot, offset) in slots.iter_mut().zip([SLOT, SLOT * 2]) {
            let mut data = [0; SLOT_SIZE];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut data)?;
            *slot = Commit::decode(&data);
        }
        let commit = slots
            .into_iter()
            .flatten()
            .max_by_key(|c| c.generation)
            .ok_or_else(invalid)?;
        if commit.base_end < BASE
            || commit.bytes > MAX_BYTES
            || commit
                .base_end
                .checked_add(commit.bytes as u64)
                .ok_or_else(invalid)?
                > file.metadata()?.len()
            || (commit.bytes == 0) != (commit.generation == 0)
        {
            return Err(invalid());
        }
        let mut journal = Self {
            commit,
            ..Self::default()
        };
        if commit.bytes > 0 {
            let mut payload = vec![0; commit.bytes];
            file.seek(SeekFrom::Start(commit.base_end))?;
            file.read_exact(&mut payload)?;
            if crc32fast::hash(&payload) != commit.crc {
                return Err(invalid());
            }
            let mut data = payload.as_slice();
            while !data.is_empty() {
                if journal.entries >= MAX_CHANGES {
                    return Err(invalid());
                }
                let path = string(&mut data)?;
                if path.len() > MAX_PATH || path.is_empty() {
                    return Err(invalid());
                }
                let record = match data.split_off_first() {
                    Some(0) => None,
                    Some(1) => Some(IndexedFile {
                        relative_path: ai_file_search_core::PathId::from_user_path(path),
                        size_bytes: integer(&mut data)?,
                        modified_unix_seconds: integer(&mut data)?,
                    }),
                    _ => return Err(invalid()),
                };
                journal.changes.insert(path.to_owned(), record);
                journal.entries += 1;
            }
        }
        Ok((BASE, commit.base_end, journal))
    }

    pub(super) fn totals(&self) -> Option<(usize, u64)> {
        (self.commit.generation != 0).then_some((self.commit.count, self.commit.total))
    }

    pub(super) fn shadows(&self, path: &str) -> bool {
        self.changes.contains_key(path)
    }

    pub(super) fn merge(
        &self,
        results: &mut Vec<IndexedFile>,
        matches: impl Fn(&str) -> bool,
        limit: usize,
    ) {
        let original = results.len();
        for file in self.changes.values().flatten() {
            if original == limit
                && file.relative_path.as_normalized()
                    >= results[original - 1].relative_path.as_normalized()
            {
                break;
            }
            if matches(file.file_name()) {
                results.push(file.clone());
                if results.len() - original == limit {
                    break;
                }
            }
        }
        if results.len() > original {
            results.sort_unstable_by(|a, b| {
                a.relative_path
                    .as_normalized()
                    .cmp(b.relative_path.as_normalized())
            });
            results.truncate(limit);
        }
    }
}

impl BinaryIndex {
    /// Opaque binding for a filesystem checkpoint. The caller also checks
    /// file identity: a replacement base must not inherit the old cursor.
    #[must_use]
    pub fn snapshot_stamp(&self) -> [u64; 3] {
        let commit = self.journal.commit;
        [
            u64::from(self.directory_crc) << 32 | u64::from(commit.crc),
            commit.generation,
            commit.bytes as u64,
        ]
    }

    /// Accept later appends only if the entire old committed prefix is intact.
    /// A torn slot selecting an earlier commit must force reconciliation.
    ///
    /// # Errors
    /// Returns an error if the committed prefix cannot be read.
    pub fn contains_snapshot(&mut self, stamp: [u64; 3]) -> io::Result<bool> {
        let current = self.snapshot_stamp();
        if stamp == current {
            return Ok(true);
        }
        if current[0] >> 32 != stamp[0] >> 32 || current[1] <= stamp[1] || current[2] <= stamp[2] {
            return Ok(false);
        }
        let mut prefix = vec![0; usize::try_from(stamp[2]).map_err(|_| invalid())?];
        self.file
            .seek(SeekFrom::Start(self.journal.commit.base_end))?;
        self.file.read_exact(&mut prefix)?;
        Ok(u64::from(crc32fast::hash(&prefix)) == stamp[0] & u64::from(u32::MAX))
    }

    // The first record of each independently decodable block is a fence key.
    // Reuse the decoded block for nearby changes within one sorted batch.
    fn locate(&mut self, path: &str, cache: &mut Lookup) -> io::Result<Option<IndexedFile>> {
        if let Some(value) = self.journal.changes.get(path) {
            return Ok(value.clone());
        }
        if self.blocks.is_empty() {
            return Ok(None);
        }
        if cache
            .files
            .first()
            .is_none_or(|f| path < f.relative_path.as_normalized())
            || cache
                .files
                .last()
                .is_none_or(|f| path > f.relative_path.as_normalized())
        {
            let mut lo = 0;
            let mut hi = self.blocks.len();
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                self.blocks[mid].load(&mut self.file, &mut cache.data)?;
                cache.name.clear();
                let first = decode_path(&mut cache.data.as_slice(), &mut cache.name)?;
                if path < first {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            self.blocks[lo].load(&mut self.file, &mut cache.data)?;
            cache.files.clear();
            let rows = BLOCK_ROWS.min(self.count - lo * BLOCK_ROWS);
            decode_block(
                &cache.data,
                rows,
                &mut cache.name,
                &mut cache.files,
                usize::MAX,
                |_| true,
            )?;
        }
        let hit = cache
            .files
            .binary_search_by(|f| f.relative_path.as_normalized().cmp(path));
        Ok(hit.ok().map(|i| cache.files[i].clone()))
    }
}

#[derive(Default)]
struct Lookup {
    files: Vec<IndexedFile>,
    data: Vec<u8>,
    name: Vec<u8>,
}

fn encode_change(delta: &mut Vec<u8>, path: &str, record: Option<&IndexedFile>) -> io::Result<()> {
    put_string(delta, path)?;
    delta.push(u8::from(record.is_some()));
    if let Some(file) = record {
        put_int(delta, file.size_bytes);
        put_int(delta, file.modified_unix_seconds);
    }
    Ok(())
}

impl BinaryIndex {
    // Return false only before any write, so a caller can safely compact instead.
    fn append(&self, guard: &IndexWriterGuard, delta: &[u8], next: &Commit) -> io::Result<bool> {
        let old = self.journal.commit;
        if old.base_end == 0
            || next.bytes > MAX_BYTES
            || self.journal.entries > MAX_CHANGES
            || !self.compatible_unicode
        {
            return Ok(false);
        }
        let mut file = OpenOptions::new().write(true).open(guard.index_path())?;
        file.seek(SeekFrom::Start(old.base_end + old.bytes as u64))?;
        file.write_all(delta)?;
        file.sync_data()?;
        file.seek(SeekFrom::Start(SLOT * (1 + next.generation % 2)))?;
        file.write_all(&next.encode())?;
        file.sync_all()?;
        Ok(true)
    }

    fn next_commit(&self, delta: &[u8], count: usize, total: u64) -> io::Result<Commit> {
        let old = self.journal.commit;
        let mut hash = crc32fast::Hasher::new_with_initial(old.crc);
        hash.update(delta);
        Ok(Commit {
            generation: old.generation.checked_add(1).ok_or_else(invalid)?,
            base_end: old.base_end,
            bytes: old.bytes + delta.len(),
            count,
            total,
            crc: hash.finalize(),
        })
    }

    pub(crate) fn append_scan(
        guard: &IndexWriterGuard,
        before: &crate::FileIndexStore,
        files: &[IndexedFile],
    ) -> io::Result<bool> {
        let Some(mut index) = Self::open(guard.index_path())? else {
            return Ok(false);
        };
        if index.journal.commit.base_end == 0 || !index.compatible_unicode {
            return Ok(false);
        }
        let mut delta = Vec::new();
        let mut fits = true;
        RefreshSummary::visit_changes(before.iter_files(), files, |file, present| {
            if !fits {
                return;
            }
            index.journal.entries += 1;
            fits = index.journal.entries <= MAX_CHANGES
                && encode_change(
                    &mut delta,
                    file.relative_path.as_normalized(),
                    present.then_some(file),
                )
                .is_ok()
                && delta.len() + index.journal.commit.bytes <= MAX_BYTES;
        });
        if !fits || delta.is_empty() {
            return Ok(false);
        }
        let total = files
            .iter()
            .try_fold(0_u64, |sum, file| sum.checked_add(file.size_bytes))
            .ok_or_else(invalid)?;
        let next = index.next_commit(&delta, files.len(), total)?;
        index.append(guard, &delta, &next)
    }
}

impl IndexWriterGuard {
    /// Reconciles a batch of root-relative file names against one binary generation.
    /// Missing files remove their records. The returned counts describe distinct inputs.
    ///
    /// # Errors
    /// Fails before publication for invalid paths, unknown scope, directory changes,
    /// damaged inputs or failed metadata reads. A final sync failure requires reopening
    /// the snapshot to determine whether the new generation was published.
    pub fn refresh_paths(
        &mut self,
        paths: &[String],
        runtime_artifacts: &[PathBuf],
    ) -> io::Result<RefreshSummary> {
        let mut index = BinaryIndex::open(self.index_path())?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "refresh_paths requires a binary index",
            )
        })?;
        let root = index
            .root
            .as_ref()
            .filter(|p| p.is_absolute())
            .ok_or_else(invalid)?;
        let policy = index.policy.clone().ok_or_else(invalid)?;
        let inspections = Scanner::new(policy).inspect_paths(
            root,
            self.index_path(),
            runtime_artifacts,
            paths,
        )?;
        let mut lookup = Lookup::default();
        let mut summary = RefreshSummary::default();
        let mut delta = Vec::new();
        let mut total = u128::from(index.total_size_bytes());
        for (id, record) in inspections {
            let path = id.as_normalized();
            let old = index.locate(path, &mut lookup)?;
            if old == record {
                summary.unchanged += 1;
                continue;
            }
            if let Some(previous) = old {
                total = total
                    .checked_sub(u128::from(previous.size_bytes))
                    .ok_or_else(invalid)?;
                if record.is_some() {
                    summary.updated += 1;
                } else {
                    summary.removed += 1;
                }
            } else {
                summary.added += 1;
            }
            encode_change(&mut delta, path, record.as_ref())?;
            if let Some(file) = &record {
                total += u128::from(file.size_bytes);
            }
            index.journal.changes.insert(path.to_owned(), record);
            index.journal.entries += 1;
        }
        if delta.is_empty() {
            return Ok(summary);
        }
        let count = index
            .file_count()
            .checked_add(summary.added)
            .and_then(|n| n.checked_sub(summary.removed))
            .ok_or_else(invalid)?;
        let next =
            index.next_commit(&delta, count, u64::try_from(total).map_err(|_| invalid())?)?;
        if !index.append(self, &delta, &next)? {
            // Upgrade legacy v2 or compact accumulated changes via the same
            // guarded temporary-file publication used by normal snapshots.
            index.journal.commit = next;
            let files = index.read_all()?;
            let (root, policy) = index.into_scope();
            let mut writer = FileIndexWriter::new(self);
            writer.use_binary_format();
            writer.set_root_path(root.ok_or_else(invalid)?);
            writer.set_scan_policy(policy.ok_or_else(invalid)?);
            writer.replace_all(files);
            writer.save()?;
        }
        Ok(summary)
    }
}
