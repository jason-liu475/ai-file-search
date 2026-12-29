use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ai_file_search_core::PathId;

use crate::writer_lock::{adjacent_lock_path, publication_prefix, resolve_index_path};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScanOptions {
    excluded_names: BTreeSet<String>,
}

impl ScanOptions {
    #[must_use]
    pub fn exclude_name(mut self, name: impl Into<String>) -> Self {
        self.excluded_names.insert(name.into());
        self
    }

    pub fn excluded_names(&self) -> impl Iterator<Item = &str> {
        self.excluded_names.iter().map(String::as_str)
    }

    fn excludes(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| self.excluded_names.contains(name))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedFile {
    pub relative_path: PathId,
    pub size_bytes: u64,
    pub modified_unix_seconds: u64,
}

#[derive(Clone, Debug)]
pub struct Scanner {
    options: ScanOptions,
}

impl Scanner {
    #[must_use]
    pub fn new(options: ScanOptions) -> Self {
        Self { options }
    }

    /// Scans `root` and returns indexed file metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when the root directory cannot be read or when a
    /// directory entry cannot be inspected.
    pub fn scan(&self, root: &Path) -> io::Result<Vec<IndexedFile>> {
        validate_root(root)?;
        self.scan_with_artifacts(root, None, |_| {})
    }

    /// Scans while excluding this index, its lock and its publication namespace.
    ///
    /// # Errors
    /// Returns an error when the root, index identity or an entry cannot be read.
    pub fn scan_for_index(&self, root: &Path, index_path: &Path) -> io::Result<Vec<IndexedFile>> {
        self.scan_for_index_with_artifacts(root, index_path, &[])
    }

    /// Also excludes resolved runtime files and their adjacent publication namespace.
    ///
    /// Missing artifacts are resolved without creating directories. Their names
    /// do not exclude similarly named user files elsewhere in the scanned tree.
    /// Each runtime file reserves only its adjacent `.<filename>.aifs-tmp-*` names.
    ///
    /// # Errors
    /// Returns an error for inaccessible roots/entries or invalid file identities.
    pub fn scan_for_index_with_artifacts(
        &self,
        root: &Path,
        index_path: &Path,
        runtime_artifacts: &[PathBuf],
    ) -> io::Result<Vec<IndexedFile>> {
        self.scan_with_directories(root, index_path, runtime_artifacts, |_| {})
    }

    /// Scans with the same exclusions as [`Self::scan_for_index_with_artifacts`].
    /// Calls `directory` once with each absolute directory path, including the
    /// root, immediately before reading its entries in the same traversal.
    ///
    /// # Errors
    /// Returns an error for inaccessible roots/entries or invalid file identities.
    pub fn scan_with_directories(
        &self,
        root: &Path,
        index_path: &Path,
        runtime_artifacts: &[PathBuf],
        directory: impl FnMut(&Path),
    ) -> io::Result<Vec<IndexedFile>> {
        validate_root(root)?;
        let root = fs::canonicalize(root)?;
        let mut artifacts = IndexArtifacts::resolve(index_path, runtime_artifacts)?;
        // Full scans historically fall back to the adjacent lock spelling.
        let _ = artifacts.resolve_lock();
        self.scan_with_artifacts(&root, Some(&artifacts), directory)
    }

    /// Inspects 1..=1024 normalized, root-relative file paths without walking the tree.
    /// Returns one result per distinct path, sorted by path. Missing and excluded
    /// files have no record. A rename needs both the old and the new path.
    /// Checks use path-based OS calls, not a snapshot of a concurrently changing tree.
    ///
    /// # Errors
    /// Invalid paths, directories, links, reparse points and inspection errors
    /// fail the whole batch. The root must exist even for deletion-only batches.
    pub fn inspect_paths(
        &self,
        root: &Path,
        index_path: &Path,
        runtime_artifacts: &[PathBuf],
        paths: &[String],
    ) -> io::Result<Vec<(PathId, Option<IndexedFile>)>> {
        if !(1..=1024).contains(&paths.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected 1..=1024 changed file paths",
            ));
        }
        let mut unique = BTreeSet::new();
        for path in paths {
            if !path.split('/').all(valid_component) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "changed paths must be normalized relative file paths",
                ));
            }
            unique.insert(path.as_str());
        }

        validate_root(root)?;
        let root = fs::canonicalize(root)?;
        let mut artifacts = IndexArtifacts::resolve(index_path, runtime_artifacts)?;
        artifacts.resolve_lock()?;
        unique
            .into_iter()
            .map(|path| {
                let id = PathId::from_user_path(path);
                let file = match self.inspect_file(&root, &artifacts, &id) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    result => result?,
                };
                Ok((id, file))
            })
            .collect()
    }

    fn inspect_file(
        &self,
        root: &Path,
        artifacts: &IndexArtifacts,
        id: &PathId,
    ) -> io::Result<Option<IndexedFile>> {
        let mut path = root.to_path_buf();
        let mut parts = id.as_normalized().split('/');
        let name = parts.next_back().expect("validated file path");
        for part in parts {
            path.push(part);
            if !inspect_component(&path)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "changed path ancestor is not a directory",
                ));
            }
            if self.options.excludes(&path) {
                return Ok(None);
            }
        }

        path.push(name);
        let metadata = inspect_component(&path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "changed path must be a regular file",
            ));
        }
        if artifacts.excludes(&path) {
            return Ok(None);
        }
        Ok(Some(IndexedFile {
            relative_path: id.clone(),
            size_bytes: metadata.len(),
            modified_unix_seconds: modified_unix_seconds(&metadata)?,
        }))
    }

    fn scan_with_artifacts(
        &self,
        root: &Path,
        artifacts: Option<&IndexArtifacts>,
        mut on_directory: impl FnMut(&Path),
    ) -> io::Result<Vec<IndexedFile>> {
        let mut files = Vec::new();
        self.scan_directory(root, root, artifacts, &mut files, &mut on_directory)?;

        files.sort_by(|left, right| {
            left.relative_path
                .as_normalized()
                .cmp(right.relative_path.as_normalized())
        });

        Ok(files)
    }

    fn scan_directory(
        &self,
        root: &Path,
        directory: &Path,
        artifacts: Option<&IndexArtifacts>,
        files: &mut Vec<IndexedFile>,
        on_directory: &mut impl FnMut(&Path),
    ) -> io::Result<()> {
        // Most directories have no index or runtime artifacts. Check their
        // parents once per directory instead of for every regular file.
        let local = artifacts.filter(|artifacts| artifacts.has_parent(directory));
        on_directory(directory);
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;

            if file_type.is_dir() {
                if self.options.excludes(&path) {
                    continue;
                }
                // Windows directory reparse points need not be symbolic links.
                #[cfg(windows)]
                if is_link(&entry.metadata()?) {
                    continue;
                }
                self.scan_directory(root, &path, artifacts, files, on_directory)?;
            } else if file_type.is_file() {
                if local.is_some_and(|artifacts| artifacts.excludes(&path)) {
                    continue;
                }
                let metadata = entry.metadata()?;
                let relative_path = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
                files.push(IndexedFile {
                    relative_path: PathId::from_user_path(&relative_path),
                    size_bytes: metadata.len(),
                    modified_unix_seconds: modified_unix_seconds(&metadata).unwrap_or(0),
                });
            }
        }

        Ok(())
    }
}

fn validate_root(root: &Path) -> io::Result<()> {
    if !non_link_metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "invalid scan root",
        ));
    }
    Ok(())
}

fn valid_component(name: &str) -> bool {
    // Check the raw spelling before PathId or the OS can collapse aliases.
    if name.trim().is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.bytes().any(|b| b < 32)
    {
        return false;
    }

    // Windows device names remain reserved even with an extension.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(suffix.as_bytes(), [b'1'..=b'9'])
                || matches!(suffix, "\u{b9}" | "\u{b2}" | "\u{b3}")
        })
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
    }
}

fn non_link_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "changed paths cannot traverse links or reparse points",
        ));
    }
    Ok(metadata)
}

fn inspect_component(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = non_link_metadata(path)?;
    // The root is already canonical. Compare each existing component before
    // descending so a case or short-name alias cannot bypass directory policy.
    #[cfg(windows)]
    if fs::canonicalize(path)? != path {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "changed path does not match its on-disk spelling",
        ));
    }
    Ok(metadata)
}

/// The Windows USN checkpoint is adjacent to the index, preserving its extension.
#[cfg(windows)]
#[must_use]
pub fn usn_checkpoint_path(index: &Path) -> PathBuf {
    let mut path = index.as_os_str().to_os_string();
    path.push(".aifs-usn");
    PathBuf::from(path)
}

/// Resolved index and runtime artifact names shared by scanners and native listeners.
pub struct IndexArtifacts {
    index: PathBuf,
    lock: PathBuf,
    publication_prefix: std::ffi::OsString,
    runtime_artifacts: BTreeSet<PathBuf>,
    runtime_publications: Vec<(PathBuf, std::ffi::OsString)>,
}

impl IndexArtifacts {
    /// # Errors
    /// Returns an error if an artifact path cannot be resolved.
    pub fn resolve(index_path: &Path, runtime_artifacts: &[PathBuf]) -> io::Result<Self> {
        let index = resolve_index_path(index_path, false)?;
        let runtime_artifacts = runtime_artifacts
            .iter()
            .map(|path| resolve_index_path(path, false));
        #[cfg(windows)]
        let runtime_artifacts = runtime_artifacts.chain([Ok(usn_checkpoint_path(&index))]);
        let runtime_artifacts = runtime_artifacts.collect::<io::Result<BTreeSet<_>>>()?;
        let runtime_publications = runtime_artifacts
            .iter()
            .map(|artifact| (artifact.clone(), publication_prefix(artifact)))
            .collect();
        Ok(Self {
            lock: adjacent_lock_path(&index),
            publication_prefix: publication_prefix(&index),
            index,
            runtime_artifacts,
            runtime_publications,
        })
    }

    fn resolve_lock(&mut self) -> io::Result<()> {
        match fs::symlink_metadata(&self.lock) {
            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
                self.lock = fs::canonicalize(&self.lock)?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn has_parent(&self, directory: &Path) -> bool {
        self.index.parent() == Some(directory)
            || self.lock.parent() == Some(directory)
            || self
                .runtime_artifacts
                .iter()
                .any(|path| path.parent() == Some(directory))
    }

    /// Checks an absolute path without performing filesystem I/O.
    #[must_use]
    pub fn excludes(&self, path: &Path) -> bool {
        if path == self.index || path == self.lock || self.runtime_artifacts.contains(path) {
            return true;
        }
        matches_publication_namespace(path, &self.index, &self.publication_prefix)
            || self
                .runtime_publications
                .iter()
                .any(|(artifact, prefix)| matches_publication_namespace(path, artifact, prefix))
    }
}

fn matches_publication_namespace(path: &Path, artifact: &Path, prefix: &std::ffi::OsStr) -> bool {
    if path.parent() != artifact.parent() {
        return false;
    }
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.as_encoded_bytes();
    let prefix = prefix.as_encoded_bytes();
    #[cfg(windows)]
    {
        name.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    }
    #[cfg(not(windows))]
    {
        name.starts_with(prefix)
    }
}

fn modified_unix_seconds(metadata: &fs::Metadata) -> io::Result<u64> {
    Ok(metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs()))
}
