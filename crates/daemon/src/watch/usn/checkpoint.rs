//! Adjacent, bounded checkpoint. Only the temporary file is written in place.
//! Directory names borrow the verified buffer and are released after recovery.
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ai_file_search_indexer::BinaryIndex;
use ai_file_search_platform::usn::{State, identity};
use serde::{Deserialize, Serialize};

use super::{AutoScope, Failure};

const MAGIC: &[u8; 8] = b"AIFSUSN1";
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_DIRECTORIES: usize = 500_000;
const MAX_HEADER: usize = 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Scope {
    volume: u32,
    pub root_id: u64,
    root: PathBuf,
    index: PathBuf,
    exclusions: Vec<String>,
    artifacts: Vec<PathBuf>,
}

impl Scope {
    pub fn capture(
        scope: &AutoScope,
        index: &Path,
        artifacts: &[PathBuf],
    ) -> Result<Self, Failure> {
        let root = identity(&scope.root).map_err(|_| "root identity unavailable")?;
        Ok(Self {
            volume: root.volume,
            root_id: root.id,
            root: scope.root.clone(),
            index: index.to_owned(),
            exclusions: scope.policy.excluded_names().map(str::to_owned).collect(),
            artifacts: artifacts.to_vec(),
        })
    }

    pub fn unchanged(&self) -> bool {
        identity(&self.root).is_ok_and(|id| id.volume == self.volume && id.id == self.root_id)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Header {
    scope: Scope,
    journal: u64,
    pub cursor: i64,
    index_volume: u32,
    index_file: u64,
    stamp: [u64; 3],
}

impl Header {
    pub fn capture(scope: Scope, state: State) -> Result<Self, Failure> {
        let file = identity(&scope.index).map_err(|_| "index unavailable")?;
        let index = BinaryIndex::open(&scope.index)
            .ok()
            .flatten()
            .ok_or("index unavailable")?;
        if file.links != 1 || !scope.unchanged() {
            return Err("identity changed");
        }
        Ok(Self {
            scope,
            journal: state.id,
            cursor: state.next,
            index_volume: file.volume,
            index_file: file.id,
            stamp: index.snapshot_stamp(),
        })
    }

    pub fn validate(&self, scope: &Scope, state: State) -> Result<BinaryIndex, Failure> {
        if &self.scope != scope {
            return Err("scope changed");
        }
        if self.journal != state.id || !(state.first..=state.next).contains(&self.cursor) {
            return Err("journal discontinuity");
        }
        let file = identity(&scope.index).map_err(|_| "index unavailable")?;
        let mut index = BinaryIndex::open(&scope.index)
            .ok()
            .flatten()
            .ok_or("index unavailable")?;
        if file.volume != self.index_volume
            || file.id != self.index_file
            || file.links != 1
            || !index.contains_snapshot(self.stamp).unwrap_or(false)
        {
            return Err("snapshot changed");
        }
        Ok(index)
    }
}

pub(super) struct Table {
    data: Vec<u8>,
    count: usize,
    offset: usize,
}

impl Table {
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            count: 0,
            offset: 0,
        }
    }

    pub fn push(&mut self, scope: &Scope, directory: &Path) -> Result<(), Failure> {
        let id = identity(directory).map_err(|_| "directory identity unavailable")?;
        let relative = directory
            .strip_prefix(&scope.root)
            .ok()
            .and_then(Path::to_str)
            .ok_or("unsupported directory name")?
            .replace('\\', "/");
        if id.volume != scope.volume
            || self.count >= MAX_DIRECTORIES
            || self.data.len() + relative.len() + 12 > MAX_BYTES
        {
            return Err("directory budget exceeded");
        }
        let len = u32::try_from(relative.len()).map_err(|_| "directory name too long")?;
        self.data.extend(id.id.to_le_bytes());
        self.data.extend(len.to_le_bytes());
        self.data.extend(relative.as_bytes());
        self.count += 1;
        Ok(())
    }

    pub fn directories(&self, root: u64) -> Result<HashMap<u64, &str>, Failure> {
        let mut data = &self.data[self.offset..];
        let mut map = HashMap::with_capacity(self.count.min(4096));
        while !data.is_empty() {
            let id = u64::from_le_bytes(take(&mut data)?);
            let path =
                std::str::from_utf8(field(&mut data)?).map_err(|_| "invalid directory table")?;
            if (path.is_empty() != (id == root))
                || path.contains(['\\', ':', '\0'])
                || (!path.is_empty() && path.split('/').any(|p| matches!(p, "" | "." | "..")))
                || map.len() >= MAX_DIRECTORIES
                || map.insert(id, path).is_some()
            {
                return Err("invalid directory table");
            }
        }
        if !map.contains_key(&root) {
            return Err("missing root");
        }
        Ok(map)
    }
}

fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N], Failure> {
    data.split_off(..N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("invalid checkpoint")
}

fn field<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], Failure> {
    let len = u32::from_le_bytes(take(data)?);
    data.split_off(..len as usize).ok_or("invalid checkpoint")
}

fn open_owned(path: &Path) -> Result<Option<File>, Failure> {
    let info = match identity(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(info) if info.links == 1 && info.size <= MAX_BYTES as u64 => info,
        _ => return Err("unsafe checkpoint"),
    };
    let mut file = File::open(path).map_err(|_| "checkpoint unavailable")?;
    let mut magic = [0; 8];
    if info.size < 8 || file.read_exact(&mut magic).is_err() || &magic != MAGIC {
        return Err("foreign checkpoint");
    }
    Ok(Some(file))
}

pub(super) fn load(path: &Path) -> Result<(Header, Table), Failure> {
    let file = open_owned(path)?.ok_or("no checkpoint")?;
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64)
        .read_to_end(&mut data)
        .map_err(|_| "checkpoint read failed")?;
    let (crc, body) = data.split_first_chunk::<4>().ok_or("short checkpoint")?;
    if data.len() > MAX_BYTES - MAGIC.len() || u32::from_le_bytes(*crc) != crc32fast::hash(body) {
        return Err("checkpoint checksum");
    }
    let mut rest = body;
    let encoded = field(&mut rest)?;
    if encoded.len() > MAX_HEADER {
        return Err("invalid checkpoint");
    }
    let header = serde_json::from_slice(encoded).map_err(|_| "invalid checkpoint")?;
    let offset = data.len() - rest.len();
    Ok((
        header,
        Table {
            data,
            count: 0,
            offset,
        },
    ))
}

pub(super) fn save(path: &Path, header: &Header, table: &Table) -> Result<(), Failure> {
    // Never overwrite an unrelated file, directory, hard link or reparse point.
    drop(open_owned(path)?);
    let encoded = serde_json::to_vec(header).map_err(|_| "unsupported checkpoint scope")?;
    let directory = &table.data[table.offset..];
    let size = 16 + encoded.len() + directory.len();
    if size > MAX_BYTES || encoded.len() > MAX_HEADER {
        return Err("checkpoint too large");
    }
    let len = u32::try_from(encoded.len())
        .map_err(|_| "invalid header")?
        .to_le_bytes();
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(&len);
    checksum.update(&encoded);
    checksum.update(directory);
    let crc = checksum.finalize().to_le_bytes();
    crate::service::publish_checkpoint(path, &[MAGIC, &crc, &len, &encoded, directory])
        .map_err(|_| "checkpoint write failed")
}
