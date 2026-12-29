use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::{fs, io};

use ai_file_search_indexer::{
    BinaryIndex, FileIndexStore, FileIndexWriter, IndexWriterGuard, IndexedFile, MemoryIndexStore,
    RefreshSummary, ScanOptions, Scanner,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run(args: impl IntoIterator<Item = impl AsRef<str>>) -> CliResult {
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect::<Vec<_>>();
    let Ok(parsed) = ParsedArgs::parse(&args) else {
        return usage_error();
    };

    match parsed.command.as_deref() {
        Some("search") if parsed.positionals.len() == 2 && !parsed.json => search(
            &parsed.positionals[0],
            &parsed.positionals[1],
            parsed.scan_options(),
        ),
        Some("index") if parsed.positionals.len() == 2 && !parsed.json => index(
            &parsed.positionals[0],
            &parsed.positionals[1],
            parsed.scan_options(),
            parsed.binary,
        ),
        Some("refresh") if parsed.positionals.len() == 2 && !parsed.json => refresh(
            &parsed.positionals[0],
            &parsed.positionals[1],
            parsed.requested_scan_options(),
        ),
        Some("refresh-paths")
            if (2..=1025).contains(&parsed.positionals.len())
                && parsed.excluded_names.is_empty() =>
        {
            refresh_paths(
                &parsed.positionals[0],
                &parsed.positionals[1..],
                parsed.output_format(),
            )
        }
        Some("status") if parsed.positionals.len() == 2 => status(
            &parsed.positionals[0],
            &parsed.positionals[1],
            parsed.requested_scan_options(),
            parsed.output_format(),
        ),
        Some("stats") if parsed.positionals.len() == 1 && parsed.excluded_names.is_empty() => {
            stats(&parsed.positionals[0], parsed.output_format())
        }
        Some("query") if parsed.positionals.len() == 2 && parsed.excluded_names.is_empty() => {
            query(
                &parsed.positionals[0],
                &parsed.positionals[1],
                parsed.output_format(),
            )
        }
        Some("bench") if parsed.positionals.len() == 2 && !parsed.json => bench(
            &parsed.positionals[0],
            &parsed.positionals[1],
            parsed.scan_options(),
        ),
        Some("fixture")
            if parsed.positionals.len() == 2
                && parsed.excluded_names.is_empty()
                && !parsed.json =>
        {
            fixture(&parsed.positionals[0], &parsed.positionals[1])
        }
        _ => usage_error(),
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ParsedArgs {
    command: Option<String>,
    positionals: Vec<String>,
    excluded_names: Vec<String>,
    binary: bool,
    json: bool,
}

impl ParsedArgs {
    fn parse(args: &[String]) -> Result<Self, ()> {
        let mut parsed = Self {
            command: args.first().cloned(),
            ..Self::default()
        };
        let mut index = 1;

        while index < args.len() {
            match args[index].as_str() {
                "--exclude-name" => {
                    let name = args.get(index + 1).ok_or(())?;
                    if name.is_empty() || name == "--binary" {
                        return Err(());
                    }
                    parsed.excluded_names.push(name.clone());
                    index += 2;
                }
                "--binary" if parsed.command.as_deref() == Some("index") && !parsed.binary => {
                    parsed.binary = true;
                    index += 1;
                }
                "--json" => {
                    parsed.json = true;
                    index += 1;
                }
                argument if argument.starts_with("--") => return Err(()),
                _ => {
                    parsed.positionals.push(args[index].clone());
                    index += 1;
                }
            }
        }

        Ok(parsed)
    }

    fn scan_options(&self) -> ScanOptions {
        self.excluded_names
            .iter()
            .fold(ScanOptions::default(), |options, name| {
                options.exclude_name(name.clone())
            })
    }

    fn requested_scan_options(&self) -> Option<ScanOptions> {
        (!self.excluded_names.is_empty()).then(|| self.scan_options())
    }

    fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputFormat {
    Text,
    Json,
}

fn search(root: &str, query: &str, options: ScanOptions) -> CliResult {
    let root = Path::new(root);
    let scanner = Scanner::new(options);
    let files = match scanner.scan(root) {
        Ok(files) => files,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };

    let mut store = MemoryIndexStore::new();
    for file in files {
        store.upsert_file(file);
    }

    let stdout = store
        .search_by_name(query)
        .iter()
        .map(|file| file.relative_path.as_normalized())
        .collect::<Vec<_>>()
        .join("\n");
    let stdout = if stdout.is_empty() {
        stdout
    } else {
        format!("{stdout}\n")
    };

    CliResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn index_open_error(error: &io::Error) -> CliResult {
    CliResult {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("index open failed: {error}\n"),
    }
}

fn query_files(path: &Path, query: &str) -> io::Result<Vec<IndexedFile>> {
    match BinaryIndex::open(path)? {
        Some(mut index) => index.search(query, usize::MAX),
        None => Ok(FileIndexStore::open(path)?.search_by_name(query)),
    }
}

fn query(index_path: &str, query: &str, output_format: OutputFormat) -> CliResult {
    let results = match query_files(Path::new(index_path), query) {
        Ok(results) => results,
        Err(error) => return index_open_error(&error),
    };
    let stdout = match output_format {
        OutputFormat::Text => format_path_results(&results),
        OutputFormat::Json => format_json_results(&results),
    };

    CliResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn format_path_results(results: &[IndexedFile]) -> String {
    let stdout = results
        .iter()
        .map(|file| file.relative_path.as_normalized())
        .collect::<Vec<_>>()
        .join("\n");

    if stdout.is_empty() {
        stdout
    } else {
        format!("{stdout}\n")
    }
}

fn format_json_results(results: &[IndexedFile]) -> String {
    let files = results
        .iter()
        .map(|file| {
            format!(
                "{{\"path\":\"{}\",\"size_bytes\":{},\"modified_unix_seconds\":{}}}",
                escape_json_string(file.relative_path.as_normalized()),
                file.size_bytes,
                file.modified_unix_seconds
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!("{{\"files\":[{files}]}}\n")
}

fn escape_json_string(value: &str) -> String {
    let mut escaped = String::new();

    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                let _ = write!(escaped, "\\u{:04x}", character as u32);
            }
            character => escaped.push(character),
        }
    }

    escaped
}

fn index_totals(path: &Path) -> io::Result<(usize, u64)> {
    if let Some(index) = BinaryIndex::open(path)? {
        return Ok((index.file_count(), index.total_size_bytes()));
    }
    let store = FileIndexStore::open(path)?;
    Ok((store.file_count(), store.total_size_bytes()))
}

fn stats(index_path: &str, output_format: OutputFormat) -> CliResult {
    let (files, total_bytes) = match index_totals(Path::new(index_path)) {
        Ok(totals) => totals,
        Err(error) => return index_open_error(&error),
    };

    let stdout = match output_format {
        OutputFormat::Text => format!("files={files}\ntotal_bytes={total_bytes}\n"),
        OutputFormat::Json => format!("{{\"files\":{files},\"total_bytes\":{total_bytes}}}\n"),
    };

    CliResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn index(root: &str, index_path: &str, options: ScanOptions, binary: bool) -> CliResult {
    let mut guard = match IndexWriterGuard::acquire(Path::new(index_path)) {
        Ok(guard) => guard,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("index lock failed: {error}\n"),
            };
        }
    };
    let root = match fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };
    let files = match Scanner::new(options.clone()).scan_for_index(&root, guard.index_path()) {
        Ok(files) => files,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };
    let file_count = files.len();

    let mut store = FileIndexWriter::new(&mut guard);
    if binary {
        store.use_binary_format();
    }
    store.set_root_path(&root);
    store.set_scan_policy(options);
    store.replace_all(files);
    if let Err(error) = store.save() {
        return CliResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("index save failed: {error}\n"),
        };
    }

    CliResult {
        exit_code: 0,
        stdout: format!("indexed {file_count} files\n"),
        stderr: String::new(),
    }
}

fn status(
    root: &str,
    index_path: &str,
    requested_options: Option<ScanOptions>,
    output_format: OutputFormat,
) -> CliResult {
    let root = Path::new(root);
    let index_path = Path::new(index_path);
    let store = match FileIndexStore::open(index_path) {
        Ok(store) => store,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("index open failed: {error}\n"),
            };
        }
    };
    let options = match store.resolve_scan_options(requested_options) {
        Ok(options) => options,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{error}\n"),
            };
        }
    };
    let root = match index_root(&store, root) {
        Ok(root) => root,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{error}\n"),
            };
        }
    };
    let files = match Scanner::new(options).scan_for_index(&root, index_path) {
        Ok(files) => files,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };
    let file_count = files.len();
    let summary = RefreshSummary::compare_ordered(store.iter_files(), files.iter());

    let stdout = match output_format {
        OutputFormat::Text => format_summary("scanned", file_count, &summary),
        OutputFormat::Json => format_json_summary(file_count, &summary),
    };

    CliResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn refresh_paths(index: &str, paths: &[String], format: OutputFormat) -> CliResult {
    let result = IndexWriterGuard::acquire(Path::new(index))
        .and_then(|mut guard| guard.refresh_paths(paths, &[]));
    match result {
        Ok(summary) => {
            let count = summary.added + summary.removed + summary.updated + summary.unchanged;
            let stdout = match format {
                OutputFormat::Text => format_summary("inspected", count, &summary),
                OutputFormat::Json => format_json_summary(count, &summary),
            };
            CliResult {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            }
        }
        Err(error) => CliResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("incremental refresh failed: {error}\n"),
        },
    }
}

fn refresh(root: &str, index_path: &str, requested_options: Option<ScanOptions>) -> CliResult {
    let root = Path::new(root);
    let mut guard = match IndexWriterGuard::acquire(Path::new(index_path)) {
        Ok(guard) => guard,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("index lock failed: {error}\n"),
            };
        }
    };
    let index_path = guard.index_path().to_path_buf();
    let mut store = match FileIndexWriter::open(&mut guard) {
        Ok(store) => store,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("index open failed: {error}\n"),
            };
        }
    };
    let options = match store.resolve_scan_options(requested_options) {
        Ok(options) => options,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{error}\n"),
            };
        }
    };
    let root = match index_root(&store, root) {
        Ok(root) => root,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{error}\n"),
            };
        }
    };
    let files = match Scanner::new(options).scan_for_index(&root, &index_path) {
        Ok(files) => files,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };
    let file_count = files.len();
    let summary = RefreshSummary::compare_ordered(store.iter_files(), files.iter());
    let publish = store.try_publish_scan(&root, &files).and_then(|published| {
        if published {
            return Ok(());
        }
        store.set_root_path(&root);
        store.replace_all(files);
        store.save()
    });
    if let Err(error) = publish {
        return CliResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("index save failed: {error}\n"),
        };
    }

    CliResult {
        exit_code: 0,
        stdout: format_summary("refreshed", file_count, &summary),
        stderr: String::new(),
    }
}

fn index_root(store: &FileIndexStore, requested_root: &Path) -> Result<PathBuf, &'static str> {
    if store.scan_policy().is_none() {
        return Ok(requested_root.to_path_buf());
    }

    let stored_root = store.root_path().ok_or("index has no stored root")?;
    let stored_root =
        fs::canonicalize(stored_root).map_err(|_| "root does not match stored index root")?;
    let requested_root =
        fs::canonicalize(requested_root).map_err(|_| "root does not match stored index root")?;
    if stored_root != requested_root {
        return Err("root does not match stored index root");
    }

    Ok(stored_root)
}

fn format_summary(action: &str, file_count: usize, summary: &RefreshSummary) -> String {
    format!(
        "{action} {file_count} files\nadded={}\nupdated={}\nremoved={}\nunchanged={}\n",
        summary.added, summary.updated, summary.removed, summary.unchanged
    )
}

fn format_json_summary(file_count: usize, summary: &RefreshSummary) -> String {
    format!(
        "{{\"scanned_files\":{file_count},\"added\":{},\"updated\":{},\"removed\":{},\"unchanged\":{}}}\n",
        summary.added, summary.updated, summary.removed, summary.unchanged
    )
}

fn usage_error() -> CliResult {
    CliResult {
        exit_code: 2,
        stdout: String::new(),
        stderr: "usage: ai-file-search <search <root> <query> [--exclude-name <name>...]|index <root> <index-file> [--exclude-name <name>...] [--binary]|refresh <root> <index-file> [--exclude-name <name>...]|refresh-paths <index-file> <path>... [--json]|status <root> <index-file> [--exclude-name <name>...] [--json]|stats <index-file> [--json]|query <index-file> <query> [--json]|bench <root> <query> [--exclude-name <name>...]|fixture <root> <count>>\n".to_owned(),
    }
}

fn bench(root: &str, query: &str, options: ScanOptions) -> CliResult {
    let root = Path::new(root);
    let scanner = Scanner::new(options);

    let scan_start = Instant::now();
    let files = match scanner.scan(root) {
        Ok(files) => files,
        Err(error) => {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("scan failed: {error}\n"),
            };
        }
    };
    let scan_ms = scan_start.elapsed().as_millis();
    let file_count = files.len();

    let mut store = MemoryIndexStore::new();
    for file in files {
        store.upsert_file(file);
    }

    let search_start = Instant::now();
    let matches = store.search_by_name(query);
    let search_ms = search_start.elapsed().as_millis();

    CliResult {
        exit_code: 0,
        stdout: format!(
            "files={file_count}\nmatches={}\nscan_ms={scan_ms}\nsearch_ms={search_ms}\n",
            matches.len()
        ),
        stderr: String::new(),
    }
}

fn fixture(root: &str, count: &str) -> CliResult {
    let count = match count.parse::<usize>() {
        Ok(count) => count,
        Err(error) => {
            return CliResult {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!("invalid count: {error}\n"),
            };
        }
    };
    let root = Path::new(root);

    for index in 0..count {
        let group = index / 1_000;
        let directory = root.join(format!("group-{group:03}"));
        if let Err(error) = fs::create_dir_all(&directory) {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("fixture directory create failed: {error}\n"),
            };
        }

        let file_path = directory.join(format!("file-{index:06}.txt"));
        let contents = format!("fixture file {index:06}\n");
        if let Err(error) = fs::write(file_path, contents) {
            return CliResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("fixture file write failed: {error}\n"),
            };
        }
    }

    CliResult {
        exit_code: 0,
        stdout: format!("generated {count} files\n"),
        stderr: String::new(),
    }
}
