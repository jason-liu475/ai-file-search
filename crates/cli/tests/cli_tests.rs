use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use ai_file_search_cli::run;
use ai_file_search_indexer::FileIndexStore;

const USAGE: &str = "usage: ai-file-search <search <root> <query> [--exclude-name <name>...]|index <root> <index-file> [--exclude-name <name>...] [--binary]|refresh <root> <index-file> [--exclude-name <name>...]|refresh-paths <index-file> <path>... [--json]|status <root> <index-file> [--exclude-name <name>...] [--json]|stats <index-file> [--json]|query <index-file> <query> [--json]|bench <root> <query> [--exclude-name <name>...]|fixture <root> <count>>\n";

#[test]
fn search_command_prints_matching_relative_paths() {
    let fixture = TestDir::new("search_command_prints_matching_relative_paths");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");

    let result = run([
        "search",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        "report",
    ]);

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "Documents/quarterly-report.pdf\n");
    assert_eq!(result.stderr, "");
}

#[test]
fn missing_arguments_return_usage_error() {
    let result = run(["search"]);

    assert_eq!(result.exit_code, 2);
    assert_eq!(result.stdout, "");
    assert_eq!(result.stderr, USAGE);
}

#[test]
fn index_command_writes_index_file() {
    let fixture = TestDir::new("index_command_writes_index_file");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    let index_path = fixture.path().join("index.txt");

    let result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stderr, "");
    assert_eq!(result.stdout, "indexed 1 files\n");
    let index_contents = fs::read_to_string(index_path).expect("index file should be readable");
    let lines = index_contents.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0], "aifs-index-v1");
    assert!(lines[1].starts_with("meta\troot\t"));
    assert_eq!(lines[2], "meta\tscan_policy\t1");

    let fields = lines[3].split('\t').collect::<Vec<_>>();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0], "6");
    assert!(
        fields[1].parse::<u64>().expect("mtime should be numeric") > 0,
        "mtime should be recorded"
    );
    assert_eq!(fields[2], "Documents/quarterly-report.pdf");
}

#[test]
fn index_command_excludes_named_directories() {
    let fixture = TestDir::new("index_command_excludes_named_directories");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("node_modules/cache.bin", "dependency cache");
    let index_path = fixture.path().join("index.txt");

    let result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
        "--exclude-name",
        "node_modules",
    ]);

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stderr, "");
    assert_eq!(result.stdout, "indexed 1 files\n");

    let index_contents = fs::read_to_string(index_path).expect("index file should be readable");
    assert!(index_contents.contains("Documents/quarterly-report.pdf"));
    assert!(!index_contents.contains("node_modules/cache.bin"));
}

#[test]
fn exclude_name_requires_a_value() {
    let fixture = TestDir::new("exclude_name_requires_a_value");
    let index_path = fixture.path().join("index.txt");

    let result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
        "--exclude-name",
    ]);

    assert_eq!(result.exit_code, 2);
    assert_eq!(result.stdout, "");
    assert_eq!(result.stderr, USAGE);
}

#[test]
fn refresh_paths_reads_only_requested_files_then_full_refresh_reconciles() {
    let fixture = TestDir::new("partial-cli");
    fixture.write_file("data/original", "old");
    fixture.stdout(&["index", "data", "idx", "--binary"]);
    fixture.remove_file("data/original");
    fixture.write_file("data/new", "newer");
    fixture.write_file("data/unreported", "extra");
    assert_eq!(
        fixture.stdout(&["refresh-paths", "idx", "original", "new", "new", "--json"]),
        "{\"scanned_files\":2,\"added\":1,\"updated\":0,\"removed\":1,\"unchanged\":0}\n"
    );
    assert_eq!(fixture.stdout(&["query", "idx", ""]), "new\n");
    let before = fs::read(fixture.path().join("idx")).unwrap();
    fixture.stdout(&["refresh", "data", "idx"]);
    assert_eq!(fixture.stdout(&["query", "idx", ""]), "new\nunreported\n");
    let after = fs::read(fixture.path().join("idx")).unwrap();
    assert!(after.len() > before.len());
    assert_eq!(&after[12288..before.len()], &before[12288..]);
}

#[test]
fn binary_index_preserves_exclusions_and_format_across_refresh() {
    let fixture = TestDir::new("binary_refresh");
    fixture.write_file("data/docs/report.txt", "report");
    fixture.write_file("data/old.txt", "old");
    fixture.write_file("data/cache/ignored.txt", "cache");
    fixture.write_file("data/private/secret.txt", "secret");
    let index_path = fixture.path().join("index.txt");
    assert_eq!(
        fixture.stdout(&[
            "index",
            "data",
            "index.txt",
            "--exclude-name",
            "private",
            "--binary",
            "--exclude-name",
            "cache",
        ]),
        "indexed 2 files\n"
    );
    let original = fs::read(&index_path).unwrap();
    assert!(original.starts_with(b"AIFSBIN2"));

    fixture.remove_file("data/old.txt");
    fixture.write_file("data/new.txt", "plan");
    fixture.write_file("data/private/another.txt", "private");
    assert_eq!(
        fixture.stdout(&["query", "index.txt", ".txt"]),
        "docs/report.txt\nold.txt\n"
    );
    assert_eq!(
        fixture.stdout(&["stats", "index.txt", "--json"]),
        "{\"files\":2,\"total_bytes\":9}\n"
    );
    assert_eq!(
        fixture.stdout(&["status", "data", "index.txt", "--json"]),
        "{\"scanned_files\":2,\"added\":1,\"updated\":0,\"removed\":1,\"unchanged\":1}\n"
    );
    assert_eq!(fs::read(&index_path).unwrap(), original);

    assert_eq!(
        fixture.stdout(&["refresh", "data", "index.txt"]),
        "refreshed 2 files\nadded=1\nupdated=0\nremoved=1\nunchanged=1\n"
    );
    assert!(fs::read(&index_path).unwrap().starts_with(b"AIFSBIN2"));
    assert_eq!(
        fixture.stdout(&["query", "index.txt", ".txt"]),
        "docs/report.txt\nnew.txt\n"
    );
    assert_eq!(
        fixture.stdout(&["stats", "index.txt"]),
        "files=2\ntotal_bytes=10\n"
    );
    assert_eq!(
        fixture.stdout(&["status", "data", "index.txt"]),
        "scanned 2 files\nadded=0\nupdated=0\nremoved=0\nunchanged=2\n"
    );
}

#[test]
fn binary_query_json_matches_v1_including_metadata() {
    let fixture = TestDir::new("binary_json");
    fixture.write_file("data/report.txt", "first");
    fixture.write_file("data/docs/report.pdf", "second");
    fixture.write_file("data/other.txt", "other");
    fixture.stdout(&["index", "data", "v1"]);
    fixture.stdout(&["index", "data", "v2", "--binary"]);
    assert!(
        fs::read(fixture.path().join("v2"))
            .unwrap()
            .starts_with(b"AIFSBIN2")
    );
    assert_eq!(
        fixture.stdout(&["query", "v2", "report", "--json"]),
        fixture.stdout(&["query", "v1", "report", "--json"])
    );
}

#[test]
fn binary_probe_distinguishes_missing_and_truncated_indexes() {
    let fixture = TestDir::new("binary_probe");
    assert_eq!(fixture.stdout(&["query", "missing", "report"]), "");
    assert_eq!(
        fixture.stdout(&["stats", "missing"]),
        "files=0\ntotal_bytes=0\n"
    );

    fixture.write_file("broken", "AIFSBIN2");
    for args in [&["query", "broken", "report"][..], &["stats", "broken"]] {
        let output = fixture.command(args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            output.stderr.starts_with(b"index open failed: "),
            "{output:?}"
        );
    }
}

#[test]
fn binary_flag_rejects_invalid_combinations_before_writing() {
    let fixture = TestDir::new("binary_usage");
    fixture.write_file("data/file.txt", "file");
    let cases: &[&[&str]] = &[
        &["index", "data", "idx", "--binary", "--binary"],
        &["index", "data", "idx", "--binary", "--json"],
        &["index", "data", "idx", "--binary=true"],
        &["index", "data", "idx", "--binary", "--exclude-name"],
        &["index", "data", "idx", "--exclude-name", "--binary"],
        &["search", "data", "file", "--binary"],
        &["refresh", "data", "idx", "--binary"],
        &["status", "data", "idx", "--binary"],
        &["query", "idx", "file", "--binary"],
        &["stats", "idx", "--binary"],
        &["bench", "data", "file", "--binary"],
        &["fixture", "data", "1", "--binary"],
    ];
    for args in cases {
        let output = fixture.command(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.stderr, USAGE.as_bytes(), "{args:?}");
    }
    assert!(!fixture.path().join("idx").exists());
}

#[test]
fn query_command_reads_saved_index_file() {
    let fixture = TestDir::new("query_command_reads_saved_index_file");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    let query_result = run([
        "query",
        index_path.to_str().expect("index path should be UTF-8"),
        "report",
    ]);

    assert_eq!(query_result.exit_code, 0);
    assert_eq!(query_result.stderr, "");
    assert_eq!(query_result.stdout, "Documents/quarterly-report.pdf\n");
}

#[test]
fn query_command_can_print_json_results_with_metadata() {
    let fixture = TestDir::new("query_command_can_print_json_results_with_metadata");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    let query_result = run([
        "query",
        index_path.to_str().expect("index path should be UTF-8"),
        "report",
        "--json",
    ]);

    assert_eq!(query_result.exit_code, 0);
    assert_eq!(query_result.stderr, "");
    assert!(query_result.stdout.starts_with(
        "{\"files\":[{\"path\":\"Documents/quarterly-report.pdf\",\"size_bytes\":6,\"modified_unix_seconds\":"
    ));
    assert!(query_result.stdout.ends_with("}]}\n"));
}

#[test]
fn json_flag_is_rejected_for_commands_without_machine_output() {
    let fixture = TestDir::new("json_flag_is_rejected_for_commands_without_machine_output");

    let result = run([
        "fixture",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        "1",
        "--json",
    ]);

    assert_eq!(result.exit_code, 2);
    assert_eq!(result.stdout, "");
    assert_eq!(result.stderr, USAGE);
}

#[test]
fn refresh_command_removes_stale_paths_from_saved_index() {
    let fixture = TestDir::new("refresh_command_removes_stale_paths_from_saved_index");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    fixture.remove_file("Documents/quarterly-report.pdf");
    let refresh_result = run([
        "refresh",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(refresh_result.exit_code, 0);
    assert_eq!(refresh_result.stderr, "");
    assert_eq!(
        refresh_result.stdout,
        "refreshed 1 files\nadded=0\nupdated=0\nremoved=1\nunchanged=1\n"
    );

    let stale_query_result = run([
        "query",
        index_path.to_str().expect("index path should be UTF-8"),
        "report",
    ]);

    assert_eq!(stale_query_result.exit_code, 0);
    assert_eq!(stale_query_result.stderr, "");
    assert_eq!(stale_query_result.stdout, "");

    let store = FileIndexStore::open(&index_path).expect("refreshed index should open");
    let canonical_root = fs::canonicalize(fixture.path()).expect("root should resolve");
    assert_eq!(store.root_path(), Some(canonical_root.as_path()));
}

#[test]
fn status_command_reports_changes_without_rewriting_index() {
    let fixture = TestDir::new("status_command_reports_changes_without_rewriting_index");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);
    let original_index_contents =
        fs::read_to_string(&index_path).expect("index file should be readable");

    fixture.remove_file("Documents/quarterly-report.pdf");
    fixture.write_file("Documents/new-plan.txt", "plan");

    let status_result = run([
        "status",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);

    assert_eq!(status_result.exit_code, 0);
    assert_eq!(status_result.stderr, "");
    assert_eq!(
        status_result.stdout,
        "scanned 2 files\nadded=1\nupdated=0\nremoved=1\nunchanged=1\n"
    );
    assert_eq!(
        fs::read_to_string(&index_path).expect("index file should stay readable"),
        original_index_contents
    );
}

#[test]
fn status_command_can_print_json_summary() {
    let fixture = TestDir::new("status_command_can_print_json_summary");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    fixture.remove_file("Documents/quarterly-report.pdf");
    fixture.write_file("Documents/new-plan.txt", "plan");

    let status_result = run([
        "status",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
        "--json",
    ]);

    assert_eq!(status_result.exit_code, 0);
    assert_eq!(status_result.stderr, "");
    assert_eq!(
        status_result.stdout,
        "{\"scanned_files\":2,\"added\":1,\"updated\":0,\"removed\":1,\"unchanged\":1}\n"
    );
}

#[test]
fn stats_command_reports_saved_index_totals_without_scanning_root() {
    let fixture = TestDir::new("stats_command_reports_saved_index_totals_without_scanning_root");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    fixture.remove_file("Documents/quarterly-report.pdf");
    let stats_result = run([
        "stats",
        index_path.to_str().expect("index path should be UTF-8"),
    ]);

    assert_eq!(stats_result.exit_code, 0);
    assert_eq!(stats_result.stderr, "");
    assert_eq!(stats_result.stdout, "files=2\ntotal_bytes=13\n");
}

#[test]
fn stats_command_can_print_json_totals() {
    let fixture = TestDir::new("stats_command_can_print_json_totals");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");
    let index_path = fixture.path().join("index.txt");

    let index_result = run([
        "index",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        index_path.to_str().expect("index path should be UTF-8"),
    ]);
    assert_eq!(index_result.exit_code, 0);

    let stats_result = run([
        "stats",
        index_path.to_str().expect("index path should be UTF-8"),
        "--json",
    ]);

    assert_eq!(stats_result.exit_code, 0);
    assert_eq!(stats_result.stderr, "");
    assert_eq!(stats_result.stdout, "{\"files\":2,\"total_bytes\":13}\n");
}

#[test]
fn bench_command_reports_scan_and_search_metrics() {
    let fixture = TestDir::new("bench_command_reports_scan_and_search_metrics");
    fixture.write_file("Documents/quarterly-report.pdf", "report");
    fixture.write_file("Downloads/archive.zip", "archive");

    let result = run([
        "bench",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        "report",
    ]);

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stderr, "");
    assert!(result.stdout.contains("files=2\n"));
    assert!(result.stdout.contains("matches=1\n"));
    assert!(result.stdout.contains("scan_ms="));
    assert!(result.stdout.contains("search_ms="));
}

#[test]
fn fixture_command_creates_deterministic_files() {
    let fixture = TestDir::new("fixture_command_creates_deterministic_files");
    let dataset = fixture.path().join("dataset");

    let result = run([
        "fixture",
        dataset.to_str().expect("dataset path should be UTF-8"),
        "3",
    ]);

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stderr, "");
    assert_eq!(result.stdout, "generated 3 files\n");
    assert!(dataset.join("group-000").join("file-000000.txt").exists());
    assert!(dataset.join("group-000").join("file-000001.txt").exists());
    assert!(dataset.join("group-000").join("file-000002.txt").exists());
}

#[test]
fn fixture_command_rejects_invalid_count() {
    let fixture = TestDir::new("fixture_command_rejects_invalid_count");

    let result = run([
        "fixture",
        fixture
            .path()
            .to_str()
            .expect("fixture path should be UTF-8"),
        "not-a-number",
    ]);

    assert_eq!(result.exit_code, 2);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.starts_with("invalid count: "));
}

struct TestDir {
    path: std::path::PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!("ai-file-search-cli-{name}-{}", std::process::id()));

        if path.exists() {
            fs::remove_dir_all(&path).expect("old fixture should be removable");
        }
        fs::create_dir_all(&path).expect("fixture directory should be created");

        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ai-file-search-cli"))
            .current_dir(self.path())
            .args(args)
            .output()
            .expect("CLI subprocess should run")
    }

    fn stdout(&self, args: &[&str]) -> String {
        let output = self.command(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn write_file(&self, relative_path: &str, contents: &str) {
        let path = self.path.join(relative_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("fixture parent directory should be created");
        }
        fs::write(path, contents).expect("fixture file should be written");
    }

    fn remove_file(&self, relative_path: &str) {
        fs::remove_file(self.path.join(relative_path)).expect("fixture file should be removed");
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if self.path.exists() {
            fs::remove_dir_all(&self.path).expect("fixture directory should be removed");
        }
    }
}
