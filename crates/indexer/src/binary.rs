//! Binary v2: signature, fixed-size filters, variable record blocks, directory,
//! then a fixed footer. All fixed-width integers are little endian.
mod children;
mod filter;
mod journal;
#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::{FileIndexStore, IndexedFile, ScanOptions, store::name_predicate};
use ai_file_search_core::PathId;
use filter::{FILTER_BYTES, Filter, Probe};

const MAGIC: &[u8; 16] = b"AIFSBIN2\xffPAGE02\n";
pub(crate) const JOURNALED: &[u8; 16] = b"AIFSBIN2\xffPAGE03\n";
const END: &[u8; 8] = b"AIFSEND2";
const BLOCK_ROWS: usize = 512;
const PAGE_BLOCKS: usize = 64;
const PAGE_BYTES: usize = FILTER_BYTES * PAGE_BLOCKS;
const CACHE_PAGES: usize = 32;
const MAX_FIRST_BLOCK: usize = 64 * 1024;
const MAX_DIRECTORY: usize = 16 * 1024 * 1024;
const MAX_BLOCK: usize = 8 * 1024 * 1024;
const MAX_PATH: usize = 1024 * 1024;
const FOOTER_LEN: u64 = 16;
const ENTRY_BYTES: usize = 12;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or damaged binary index",
    )
}

pub(crate) fn detect(prefix: &[u8]) -> io::Result<bool> {
    if prefix.starts_with(MAGIC) || prefix.starts_with(JOURNALED) {
        return Ok(true);
    }
    // Never interpret an unknown binary version or a broken signature as paths.
    if prefix == &MAGIC[..8]
        || prefix.starts_with(b"AIFSBIN") && prefix.get(8) == Some(&0xff)
        || prefix.get(8..16) == Some(&MAGIC[8..])
        || prefix.get(8..16) == Some(&JOURNALED[8..])
    {
        return Err(invalid());
    }
    Ok(false)
}

fn put_int(dest: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        dest.push((value.to_le_bytes()[0] & 127) | 128);
        value >>= 7;
    }
    dest.push(value.to_le_bytes()[0]);
}

fn integer(data: &mut &[u8]) -> io::Result<u64> {
    let mut n = 0;
    for shift in (0..=63).step_by(7) {
        let b = *data.split_off_first().ok_or_else(invalid)?;
        if shift == 63 && b > 1 {
            return Err(invalid());
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(invalid())
}

fn length(data: &mut &[u8]) -> io::Result<usize> {
    usize::try_from(integer(data)?).map_err(|_| invalid())
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    data.split_off(..n).ok_or_else(invalid)
}

fn word(data: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        take(data, 4)?.try_into().map_err(|_| invalid())?,
    ))
}

fn string<'a>(data: &mut &'a [u8]) -> io::Result<&'a str> {
    let n = length(data)?;
    std::str::from_utf8(take(data, n)?).map_err(|_| invalid())
}

fn put_string(out: &mut Vec<u8>, value: &str) -> io::Result<()> {
    if value.len() > MAX_PATH || out.len() + value.len() > MAX_DIRECTORY {
        return Err(invalid());
    }
    put_int(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn scope_header(store: &FileIndexStore) -> io::Result<Vec<u8>> {
    let (major, minor, patch) = char::UNICODE_VERSION;
    let mut header = vec![major, minor, patch];
    put_int(&mut header, store.file_count() as u64);
    let total = store
        .iter_files()
        .try_fold(0_u64, |n, f| n.checked_add(f.size_bytes))
        .ok_or_else(invalid)?;
    put_int(&mut header, total);
    header.push(u8::from(store.root_path().is_some()));
    if let Some(root) = store.root_path() {
        put_string(&mut header, root.to_str().ok_or_else(invalid)?)?;
    }
    // Zero denotes unknown policy, one denotes a known empty exclusion set.
    if let Some(policy) = store.scan_policy() {
        put_int(&mut header, policy.excluded_names().count() as u64 + 1);
        for name in policy.excluded_names() {
            put_string(&mut header, name)?;
        }
    } else {
        put_int(&mut header, 0);
    }
    Ok(header)
}

fn read_scope(data: &mut &[u8]) -> io::Result<(Option<PathBuf>, Option<ScanOptions>)> {
    let root = match data.split_off_first() {
        Some(0) => None,
        Some(1) => Some(PathBuf::from(string(data)?)),
        _ => return Err(invalid()),
    };
    let marker = length(data)?;
    let mut policy = ScanOptions::default();
    for _ in 1..marker {
        policy = policy.exclude_name(string(data)?);
    }
    Ok((root, (marker != 0).then_some(policy)))
}

fn encode<'a>(
    records: impl Iterator<Item = &'a IndexedFile>,
    block: &mut Vec<u8>,
) -> io::Result<Filter> {
    let mut filter = Filter::new();
    let mut previous = "";
    block.clear();
    for file in records {
        filter.insert(file.file_name());
        let path = file.relative_path.as_normalized();
        if path.len() > MAX_PATH {
            return Err(invalid());
        }
        // Prefixes may end inside a UTF-8 sequence. Decode only after joining bytes.
        let prefix = path
            .bytes()
            .zip(previous.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        put_int(block, prefix as u64);
        put_int(block, (path.len() - prefix) as u64);
        block.extend_from_slice(&path.as_bytes()[prefix..]);
        put_int(block, file.size_bytes);
        put_int(block, file.modified_unix_seconds);
        previous = path;
        if block.len() > MAX_BLOCK {
            return Err(invalid());
        }
    }
    Ok(filter)
}

pub(crate) fn write(store: &FileIndexStore, output: &mut BufWriter<File>) -> io::Result<()> {
    let mut directory = scope_header(store)?;
    let blocks = store.file_count().div_ceil(BLOCK_ROWS);
    if directory.len() + blocks * ENTRY_BYTES > MAX_DIRECTORY {
        return Err(invalid());
    }
    output.write_all(JOURNALED)?;
    let mut filter_position = journal::BASE;
    output.seek(SeekFrom::Start(
        filter_position + blocks as u64 * FILTER_BYTES as u64,
    ))?;
    let mut files = store.iter_files();
    let mut data = Vec::new();
    let mut page = Vec::with_capacity(PAGE_BYTES);
    for i in 0..blocks {
        let filter = encode(files.by_ref().take(BLOCK_ROWS), &mut data)?;
        output.write_all(&data)?;
        let size = u32::try_from(data.len()).map_err(|_| invalid())?;
        directory.extend_from_slice(&size.to_le_bytes());
        directory.extend_from_slice(&crc32fast::hash(&data).to_le_bytes());
        directory.extend_from_slice(&crc32fast::hash(filter.bytes()).to_le_bytes());
        page.extend_from_slice(filter.bytes());
        if page.len() == PAGE_BYTES || i + 1 == blocks {
            // Backfill one contiguous page; never retain all filters during a save.
            let end = output.stream_position()?;
            output.seek(SeekFrom::Start(filter_position))?;
            output.write_all(&page)?;
            filter_position += page.len() as u64;
            output.seek(SeekFrom::Start(end))?;
            page.clear();
        }
    }
    output.write_all(&directory)?;
    let len = u32::try_from(directory.len()).map_err(|_| invalid())?;
    output.write_all(&len.to_le_bytes())?;
    output.write_all(&crc32fast::hash(&directory).to_le_bytes())?;
    output.write_all(END)?;
    journal::initialize(output)
}

struct Block {
    offset: u64,
    size: usize,
    checksum: u32,
    filter_checksum: u32,
}

impl Block {
    fn load(&self, file: &mut File, data: &mut Vec<u8>) -> io::Result<()> {
        file.seek(SeekFrom::Start(self.offset))?;
        self.read(file, data)
    }

    fn read(&self, reader: &mut impl Read, data: &mut Vec<u8>) -> io::Result<()> {
        data.resize(self.size, 0);
        reader.read_exact(data)?;
        if crc32fast::hash(data) != self.checksum {
            return Err(invalid());
        }
        Ok(())
    }
}

/// A stable read handle for one v2 generation. Opens only its directory;
/// search fetches filter pages and matching blocks on demand.
pub struct BinaryIndex {
    file: File,
    directory_crc: u32,
    base: u64,
    journal: journal::Journal,
    blocks: Vec<Block>,
    count: usize,
    total: u64,
    root: Option<PathBuf>,
    policy: Option<ScanOptions>,
    pages: Vec<Option<Box<[u8]>>>,
    first: Option<Box<[u8]>>,
    compatible_unicode: bool,
    #[cfg(test)]
    decoded_blocks: usize,
    #[cfg(test)]
    loaded_pages: usize,
}

impl BinaryIndex {
    /// Returns None for missing files and legacy text snapshots.
    ///
    /// # Errors
    /// Fails on unreadable files, unknown binary versions or an invalid directory.
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut header = [0; MAGIC.len()];
        let mut n = 0;
        while n < header.len() {
            let read = file.read(&mut header[n..])?;
            if read == 0 {
                break;
            }
            n += read;
        }
        if !detect(&header[..n])? {
            return Ok(None);
        }
        Self::from_file(file, header == *JOURNALED).map(Some)
    }

    pub(crate) fn from_file(mut file: File, journaled: bool) -> io::Result<Self> {
        let (base, size, journal) = journal::Journal::open(&mut file, journaled)?;
        let footer = size.checked_sub(FOOTER_LEN).ok_or_else(invalid)?;
        file.seek(SeekFrom::Start(footer))?;
        let mut tail = [0; 16];
        file.read_exact(&mut tail)?;
        let mut bytes = tail.as_slice();
        let len = word(&mut bytes)? as usize;
        let checksum = word(&mut bytes)?;
        if bytes != END || len > MAX_DIRECTORY || len as u64 > footer {
            return Err(invalid());
        }
        let start = footer - len as u64;
        file.seek(SeekFrom::Start(start))?;
        let mut directory = vec![0; len];
        file.read_exact(&mut directory)?;
        if crc32fast::hash(&directory) != checksum {
            return Err(invalid());
        }
        let mut data = directory.as_slice();
        // A Rust upgrade can change Unicode case mappings. In that case the
        // saved windows no longer prove absence, even for some ASCII searches.
        let (major, minor, patch) = char::UNICODE_VERSION;
        let compatible_unicode = take(&mut data, 3)? == [major, minor, patch];
        let count = length(&mut data)?;
        let total = integer(&mut data)?;
        let (root, policy) = read_scope(&mut data)?;
        let n = count.div_ceil(BLOCK_ROWS);
        if n.checked_mul(ENTRY_BYTES) != Some(data.len()) {
            return Err(invalid());
        }
        let mut offset = base + n as u64 * FILTER_BYTES as u64;
        let mut blocks = Vec::with_capacity(n);
        for _ in 0..n {
            let size = word(&mut data)? as usize;
            if !(1..=MAX_BLOCK).contains(&size) {
                return Err(invalid());
            }
            blocks.push(Block {
                offset,
                size,
                checksum: word(&mut data)?,
                filter_checksum: word(&mut data)?,
            });
            offset += size as u64;
        }
        if offset != start {
            return Err(invalid());
        }
        Ok(Self {
            file,
            directory_crc: checksum,
            base,
            journal,
            blocks,
            count,
            total,
            root,
            policy,
            pages: vec![None; n.div_ceil(PAGE_BLOCKS).min(CACHE_PAGES)],
            first: None,
            compatible_unicode,
            #[cfg(test)]
            decoded_blocks: 0,
            #[cfg(test)]
            loaded_pages: 0,
        })
    }

    #[must_use]
    pub fn file_count(&self) -> usize {
        self.journal.totals().map_or(self.count, |t| t.0)
    }

    #[must_use]
    pub fn total_size_bytes(&self) -> u64 {
        self.journal.totals().map_or(self.total, |t| t.1)
    }

    /// Takes the persisted scope without materializing the file records.
    #[must_use]
    pub fn into_scope(self) -> (Option<PathBuf>, Option<ScanOptions>) {
        (self.root, self.policy)
    }

    // A full read is used only for refresh, status and the snapshot API.
    pub(crate) fn read_all(&mut self) -> io::Result<Vec<IndexedFile>> {
        // Follow the physical layout for a full refresh. Discard each validated
        // filter page immediately, then read all records with no per-block seeks.
        self.file.seek(SeekFrom::Start(self.base))?;
        let mut data = Vec::new();
        for blocks in self.blocks.chunks(PAGE_BLOCKS) {
            data.resize(blocks.len() * FILTER_BYTES, 0);
            read_page(&mut self.file, blocks, &mut data)?;
        }
        let mut reader = io::BufReader::with_capacity(128 * 1024, &mut self.file);
        let mut files = Vec::new();
        let mut name = Vec::new();
        for block in &self.blocks {
            block.read(&mut reader, &mut data)?;
            let rows = (self.count - files.len()).min(BLOCK_ROWS);
            decode_block(&data, rows, &mut name, &mut files, usize::MAX, |_| true)?;
        }
        if files.len() != self.count
            || files
                .iter()
                .try_fold(0_u64, |total, f| total.checked_add(f.size_bytes))
                != Some(self.total)
            || !files.is_sorted_by(|a, b| {
                a.relative_path.as_normalized() < b.relative_path.as_normalized()
            })
        {
            return Err(invalid());
        }
        if self.journal.totals().is_some() {
            files.retain(|file| !self.journal.shadows(file.relative_path.as_normalized()));
            self.journal.merge(&mut files, |_| true, usize::MAX);
            if files.len() != self.file_count()
                || files
                    .iter()
                    .try_fold(0_u64, |n, f| n.checked_add(f.size_bytes))
                    != Some(self.total_size_bytes())
            {
                return Err(invalid());
            }
        }
        Ok(files)
    }

    /// Returns the first matching paths in normalized path order.
    ///
    /// # Errors
    /// Fails if a page or block needed for this query cannot be read or validated.
    pub fn search(&mut self, query: &str, limit: usize) -> io::Result<Vec<IndexedFile>> {
        let mut results = Vec::new();
        if limit == 0 {
            return Ok(results);
        }
        let probe = Probe::new(query);
        let matches = name_predicate(query);
        let include = |path: &str| {
            matches(path.rsplit('/').next().unwrap_or_default()) && !self.journal.shadows(path)
        };
        let mut data = Vec::new();
        let mut name = Vec::new();
        'pages: for (p, blocks) in self.blocks.chunks(PAGE_BLOCKS).enumerate() {
            let mut temporary = None;
            let slot = self.pages.get_mut(p).unwrap_or(&mut temporary);
            if slot.is_none() {
                let offset = self.base + p as u64 * PAGE_BYTES as u64;
                self.file.seek(SeekFrom::Start(offset))?;
                let mut page = vec![0; blocks.len() * FILTER_BYTES].into_boxed_slice();
                read_page(&mut self.file, blocks, &mut page)?;
                *slot = Some(page);
                #[cfg(test)]
                {
                    self.loaded_pages += 1;
                }
            }
            let filters = slot
                .as_deref()
                .ok_or_else(invalid)?
                .chunks_exact(FILTER_BYTES);
            for (j, (filter, block)) in filters.zip(blocks).enumerate() {
                if self.compatible_unicode && !probe.may_match(filter) {
                    continue;
                }
                let start = (p * PAGE_BLOCKS + j) * BLOCK_ROWS;
                let input = if start == 0 && block.size <= MAX_FIRST_BLOCK {
                    if self.first.is_none() {
                        block.load(&mut self.file, &mut data)?;
                        self.first = Some(std::mem::take(&mut data).into_boxed_slice());
                    }
                    self.first.as_deref().ok_or_else(invalid)?
                } else {
                    block.load(&mut self.file, &mut data)?;
                    data.as_slice()
                };
                #[cfg(test)]
                {
                    self.decoded_blocks += 1;
                }
                let rows = BLOCK_ROWS.min(self.count - start);
                decode_block(input, rows, &mut name, &mut results, limit, include)?;
                if results.len() == limit {
                    break 'pages;
                }
            }
        }
        self.journal.merge(&mut results, matches, limit);
        Ok(results)
    }
}

fn read_page(file: &mut File, blocks: &[Block], page: &mut [u8]) -> io::Result<()> {
    file.read_exact(page)?;
    for (chunk, block) in page.chunks_exact(FILTER_BYTES).zip(blocks) {
        if crc32fast::hash(chunk) != block.filter_checksum {
            return Err(invalid());
        }
    }
    Ok(())
}

fn decode_block(
    mut input: &[u8],
    rows: usize,
    name: &mut Vec<u8>,
    results: &mut Vec<IndexedFile>,
    limit: usize,
    matches: impl Fn(&str) -> bool,
) -> io::Result<()> {
    name.clear();
    for _ in 0..rows {
        let path = decode_path(&mut input, name)?;
        let size_bytes = integer(&mut input)?;
        let modified_unix_seconds = integer(&mut input)?;
        if matches(path) {
            results.push(IndexedFile {
                relative_path: PathId::from_user_path(path),
                size_bytes,
                modified_unix_seconds,
            });
            if results.len() == limit {
                return Ok(());
            }
        }
    }
    if !input.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

fn decode_path<'a>(data: &mut &[u8], name: &'a mut Vec<u8>) -> io::Result<&'a str> {
    let prefix = length(data)?;
    let suffix = length(data)?;
    if prefix > name.len() || suffix > MAX_PATH - prefix {
        return Err(invalid());
    }
    name.truncate(prefix);
    name.extend_from_slice(take(data, suffix)?);
    std::str::from_utf8(name).map_err(|_| invalid())
}
