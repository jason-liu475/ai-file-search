use super::{BLOCK_ROWS, BinaryIndex, IndexedFile, PathId, decode_path, integer, invalid, io};

// A wide directory can have few files but many unrelated subtrees. Bound
// random I/O, including fence probes, before falling back to reconciliation.
const MAX_READS: usize = 256;
const MAX_BYTES: usize = 32 * 1024 * 1024;

fn too_wide() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "directory exceeds the indexed child lookup budget",
    )
}

// '/' is immediately followed by '0' in byte order. Thus "dir/x0" is the
// first possible key after every "dir/x/..." and may itself be a file.
fn subtree_end(prefix: &str, relative: &str) -> Option<String> {
    let (child, _) = relative.split_once('/')?;
    Some(format!("{prefix}{child}0"))
}

#[derive(Default)]
struct BlockCursor {
    data: Vec<u8>,
    name: Vec<u8>,
    reads: usize,
    bytes: usize,
}

impl BlockCursor {
    fn load(&mut self, index: &mut BinaryIndex, position: usize) -> io::Result<()> {
        let block = &index.blocks[position];
        self.reads += 1;
        self.bytes += block.size;
        if self.reads > MAX_READS || self.bytes > MAX_BYTES {
            return Err(too_wide());
        }
        block.load(&mut index.file, &mut self.data)?;
        self.name.clear();
        #[cfg(test)]
        {
            index.decoded_blocks += 1;
        }
        Ok(())
    }

    // Each block starts with an independently decodable path. Find the last
    // fence <= key, or keep the first unread block if its fence is already past it.
    fn seek(&mut self, index: &mut BinaryIndex, mut lo: usize, key: &str) -> io::Result<usize> {
        let mut hi = index.blocks.len();
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            self.load(index, mid)?;
            let first = decode_path(&mut self.data.as_slice(), &mut self.name)?;
            if first <= key {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

impl BinaryIndex {
    /// Lists saved direct files in normalized path order. `directory` is a
    /// normalized root-relative directory without a trailing slash, or "" for root.
    ///
    /// # Errors
    /// Returns `InvalidInput` instead of partial results when more than `limit`
    /// files are visible or the block read budget is exhausted. Propagates
    /// read and validation failures for the blocks needed by this lookup.
    pub fn direct_children(
        &mut self,
        directory: &str,
        limit: usize,
    ) -> io::Result<Vec<IndexedFile>> {
        let mut prefix = directory.to_owned();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        let mut files = Vec::new();
        let mut start = prefix.clone();
        'journal: loop {
            for (path, record) in self.journal.changes.range(start..) {
                let Some(relative) = path.strip_prefix(&prefix) else {
                    break 'journal;
                };
                if let Some(next) = subtree_end(&prefix, relative) {
                    start = next;
                    continue 'journal;
                }
                if let Some(file) = record {
                    if files.len() == limit {
                        return Err(too_wide());
                    }
                    files.push(file.clone());
                }
            }
            break;
        }
        let overlay = files.len();
        self.base_children(&prefix, limit, &mut files)?;
        if overlay != 0 && files.len() > overlay {
            files.sort_unstable_by(|a, b| {
                a.relative_path
                    .as_normalized()
                    .cmp(b.relative_path.as_normalized())
            });
        }
        Ok(files)
    }

    fn base_children(
        &mut self,
        prefix: &str,
        limit: usize,
        files: &mut Vec<IndexedFile>,
    ) -> io::Result<()> {
        let mut cursor = BlockCursor::default();
        let mut lower = prefix.to_owned();
        let mut position = 0;
        while position < self.blocks.len() {
            if !lower.is_empty() {
                position = cursor.seek(self, position, &lower)?;
            }
            cursor.load(self, position)?;
            let mut input = cursor.data.as_slice();
            let rows = BLOCK_ROWS.min(self.count - position * BLOCK_ROWS);
            for _ in 0..rows {
                let path = decode_path(&mut input, &mut cursor.name)?;
                let size_bytes = integer(&mut input)?;
                let modified_unix_seconds = integer(&mut input)?;
                if path < lower.as_str() {
                    continue;
                }
                let Some(relative) = path.strip_prefix(prefix) else {
                    return Ok(());
                };
                if let Some(next) = subtree_end(prefix, relative) {
                    lower = next;
                    continue;
                }
                lower.clear();
                if !self.journal.shadows(path) {
                    if files.len() == limit {
                        return Err(too_wide());
                    }
                    files.push(IndexedFile {
                        relative_path: PathId::from_user_path(path),
                        size_bytes,
                        modified_unix_seconds,
                    });
                }
            }
            if !input.is_empty() {
                return Err(invalid());
            }
            position += 1;
        }
        Ok(())
    }
}
