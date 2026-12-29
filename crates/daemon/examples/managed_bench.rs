//! Release-mode benchmark against a real, isolated managed child.
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ai_file_search_core::PathId;
use ai_file_search_daemon::{send_ipc_request, service::SERVICE_STATE_ENV};
use ai_file_search_indexer::{FileIndexWriter, IndexWriterGuard, IndexedFile, ScanOptions};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

const SIZE_BYTES: u64 = 4;
const MODIFIED_UNIX_SECONDS: u64 = 1;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn relative_path(i: usize) -> String {
    format!("group-{:05}/Message-{i:07}.txt", i / 1000)
}

// Keep the original text fixture independent of the current writer's default format.
fn write_v1_index(path: &Path, root: &Path, count: usize) {
    let mut index = BufWriter::new(File::create(path).unwrap());
    writeln!(index, "aifs-index-v1\nmeta\tscan_policy\t1").unwrap();
    writeln!(
        index,
        "meta\troot\t{}",
        root.to_str().unwrap().replace('\\', "\\\\")
    )
    .unwrap();
    for i in 0..count {
        writeln!(
            index,
            "{SIZE_BYTES}\t{MODIFIED_UNIX_SECONDS}\t{}",
            relative_path(i)
        )
        .unwrap();
    }
    index.flush().unwrap();
}

fn write_binary_index(path: &Path, root: &Path, count: usize) {
    let mut guard = IndexWriterGuard::acquire(path).unwrap();
    let mut writer = FileIndexWriter::new(&mut guard);
    writer.use_binary_format();
    let files = (0..count)
        .map(|i| IndexedFile {
            relative_path: PathId::from_user_path(&relative_path(i)),
            size_bytes: SIZE_BYTES,
            modified_unix_seconds: MODIFIED_UNIX_SECONDS,
        })
        .collect();
    writer.replace_all(files);
    writer.set_root_path(root);
    writer.set_scan_policy(ScanOptions::default());
    writer.save().unwrap();
}

fn fixture(count: usize, real: bool, binary_index: bool) -> (Fixture, String) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("aifs-b-{}-{nonce:x}", std::process::id());
    #[cfg(windows)]
    let path = std::env::temp_dir().join(&name);
    #[cfg(unix)]
    let path = Path::new("/tmp").join(&name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    }
    #[cfg(windows)]
    fs::create_dir(&path).unwrap();
    let fixture = Fixture(fs::canonicalize(path).unwrap());
    let root = fixture.0.join("root");
    fs::create_dir(&root).unwrap();
    let mut real_files_us = 0;
    if real {
        let start = Instant::now();
        for i in 0..count {
            let file = root.join(relative_path(i));
            if i.is_multiple_of(1000) {
                fs::create_dir(file.parent().unwrap()).unwrap();
            }
            fs::write(file, b"data").unwrap();
        }
        real_files_us = start.elapsed().as_micros();
    }
    let index = fixture.0.join("index");
    let start = Instant::now();
    if binary_index {
        write_binary_index(&index, &root, count);
    } else {
        write_v1_index(&index, &root, count);
    }
    let index_build_us = start.elapsed().as_micros();
    let index_bytes = fs::metadata(index).unwrap().len();
    println!(
        "index_bytes={index_bytes} index_build_us={index_build_us} real_files_us={real_files_us}"
    );
    let endpoint = if cfg!(windows) {
        name
    } else {
        fixture.0.join("s.sock").to_str().unwrap().to_owned()
    };
    (fixture, endpoint)
}

async fn request(endpoint: &str, line: &str) -> Value {
    let reply = timeout(Duration::from_mins(1), send_ipc_request(endpoint, line))
        .await
        .unwrap()
        .unwrap();
    let value: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(value["id"], 1);
    assert!(value.get("error").is_none(), "{value}");
    value
}

fn request_line(method: &str, query: &str) -> String {
    json!({"id":1,"method":method,"params":{"query":query,"limit":20}}).to_string()
}

async fn measure(endpoint: &str, method: &str, query: &str, expected: usize, samples: usize) {
    let line = request_line(method, query);
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        let response = request(endpoint, &line).await;
        times.push(start.elapsed().as_micros());
        let result = &response["result"];
        match method {
            "search" => assert_eq!(result["files"].as_array().unwrap().len(), expected),
            "stats" => assert_eq!(result["files"], expected),
            "refresh" | "index_status" => {
                assert_eq!(result["scanned_files"], expected);
                assert_eq!(result["unchanged"], expected);
            }
            _ => unreachable!(),
        }
    }
    report(method, query, times);
}

// Pick one record per disjoint range, shuffling as we go. Fixed-seed xorshift64
// keeps the same workload across formats without allocating a full record list.
fn mixed_targets(count: usize, samples: usize) -> Vec<usize> {
    let mut state = 0x4149_4653_u64;
    let mut pick = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % bound as u64).unwrap()
    };
    let n = samples.min(count);
    let mut targets = Vec::with_capacity(n);
    let mut start = 0;
    for i in 0..n {
        let width = count / n + usize::from(i < count % n);
        targets.push(start + pick(width));
        targets.swap(i, pick(i + 1));
        start += width;
    }
    targets
}

async fn measure_mix(endpoint: &str, count: usize, samples: usize) {
    let targets = mixed_targets(count, samples);
    let mut times = Vec::with_capacity(targets.len());
    for i in targets {
        let query = format!("message-{i:07}.txt");
        let line = request_line("search", &query);
        let start = Instant::now();
        let response = request(endpoint, &line).await;
        times.push(start.elapsed().as_micros());
        let files = response["result"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "{query}");
        assert_eq!(files[0]["path"], relative_path(i), "{query}");
        assert_eq!(files[0]["size_bytes"], SIZE_BYTES, "{query}");
        assert_eq!(
            files[0]["modified_unix_seconds"], MODIFIED_UNIX_SECONDS,
            "{query}"
        );
    }
    report("search", "mix", times);
}

fn report(method: &str, query: &str, mut times: Vec<u128>) {
    let samples = times.len();
    let first = times[0];
    times.sort_unstable();
    println!(
        "{method} {query} n={samples} first_us={first} p50_us={} p95_us={} max_us={}",
        times[(samples - 1) / 2],
        times[(samples * 95).div_ceil(100) - 1],
        times[samples - 1]
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    let [_, binary, count, samples, mode] = args.as_slice() else {
        panic!(
            "usage: managed_bench <daemon> <records> <samples> <metadata|real|binary|binary-real>"
        );
    };
    let (count, samples): (usize, usize) = (count.parse().unwrap(), samples.parse().unwrap());
    assert!(count >= 20 && samples > 0);
    let (real, binary_index) = match mode.as_str() {
        "metadata" => (false, false),
        "real" => (true, false),
        "binary" => (false, true),
        "binary-real" => (true, true),
        _ => panic!("unknown benchmark mode: {mode}"),
    };
    let (fixture, endpoint) = fixture(count, real, binary_index);
    let mut service = Service(
        Command::new(Path::new(binary))
            .env(SERVICE_STATE_ENV, fixture.0.join("state.json"))
            .arg("service-run")
            .arg(fixture.0.join("index"))
            .arg(&endpoint)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let ping = r#"{"id":1,"method":"ping"}"#;
    timeout(Duration::from_secs(10), async {
        loop {
            assert!(service.0.try_wait().unwrap().is_none());
            if let Ok(line) = send_ipc_request(&endpoint, ping).await {
                let value: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(value["result"]["service"]["pid"], service.0.id());
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    println!("records={count} mode={mode} pid={}", service.0.id());
    measure(&endpoint, "search", "message", 20, 1).await;
    measure(&endpoint, "search", "message", 20, samples).await;
    measure(&endpoint, "search", "absent", 0, samples).await;
    if std::env::var_os("AIFS_BENCH_SHORT").is_some() {
        measure(&endpoint, "search", "m", 20, samples).await;
        measure(&endpoint, "search", "tx", 20, samples).await;
        measure(&endpoint, "search", "Z", 0, samples).await;
        measure(&endpoint, "search", "txt", 20, samples).await;
    }
    let measure_tail = std::env::var_os("AIFS_BENCH_TAIL").is_some();
    if measure_tail {
        let tail = format!("message-{:07}.txt", count - 1);
        measure(&endpoint, "search", &tail, 1, samples).await;
    }
    measure(&endpoint, "stats", "", count, samples).await;
    if std::env::var("AIFS_BENCH_MIX").as_deref() == Ok("1") {
        measure_mix(&endpoint, count - usize::from(measure_tail), samples).await;
    }
    if std::env::var_os("AIFS_BENCH_IDLE").is_some() {
        sleep(Duration::from_secs(19)).await;
    }
    if real {
        let _ = request(&endpoint, r#"{"id":1,"method":"refresh"}"#).await;
        measure(&endpoint, "index_status", "", count, samples).await;
        measure(&endpoint, "refresh", "", count, samples).await;
    }
    let _ = request(&endpoint, r#"{"id":1,"method":"shutdown"}"#).await;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = service.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(test)]
mod tests {
    use ai_file_search_indexer::{BinaryIndex, FileIndexStore};

    use super::{fixture, mixed_targets, write_binary_index};

    #[test]
    fn mix_is_repeatable_and_samples_each_range_once() {
        let mut targets = mixed_targets(100_000, 40);
        assert_eq!(targets, mixed_targets(100_000, 40));
        assert!(!targets.is_sorted());
        targets.sort_unstable();
        assert!(targets.iter().map(|i| i / 2500).eq(0..40));

        // A 20-record benchmark with the tail reserved has only 19 fresh queries.
        let mut capped = mixed_targets(19, 40);
        capped.sort_unstable();
        assert!(capped.into_iter().eq(0..19));
    }

    #[test]
    fn binary_matches_v1_across_group_boundary() {
        let (dir, _) = fixture(1001, false, false);
        let text_path = dir.0.join("index");
        assert!(BinaryIndex::open(&text_path).unwrap().is_none());
        let v1 = FileIndexStore::open(&text_path).unwrap();
        let path = dir.0.join("binary");
        write_binary_index(&path, &dir.0.join("root"), 1001);
        assert!(BinaryIndex::open(&path).unwrap().is_some());
        let binary = FileIndexStore::open(&path).unwrap();
        assert_eq!(binary.root_path(), v1.root_path());
        assert_eq!(binary.scan_policy(), v1.scan_policy());
        assert_eq!(binary.file_count(), 1001);
        assert!(binary.iter_files().eq(v1.iter_files()));
    }
}
