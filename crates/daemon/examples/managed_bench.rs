//! Release-mode benchmark against a real, isolated managed child.
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ai_file_search_daemon::{send_ipc_request, service::SERVICE_STATE_ENV};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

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

fn fixture(count: usize, real: bool) -> (Fixture, String) {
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
    let mut index = BufWriter::new(File::create(fixture.0.join("index")).unwrap());
    writeln!(index, "aifs-index-v1\nmeta\tscan_policy\t1").unwrap();
    writeln!(
        index,
        "meta\troot\t{}",
        root.to_str().unwrap().replace('\\', "\\\\")
    )
    .unwrap();
    for i in 0..count {
        let group = format!("group-{:05}", i / 1000);
        let file = format!("{group}/Message-{i:07}.txt");
        if real {
            if i.is_multiple_of(1000) {
                fs::create_dir(root.join(&group)).unwrap();
            }
            fs::write(root.join(&file), b"data").unwrap();
        }
        writeln!(index, "4\t1\t{file}").unwrap();
    }
    index.flush().unwrap();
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

async fn measure(endpoint: &str, method: &str, query: &str, expected: usize, samples: usize) {
    let line = json!({"id":1,"method":method,"params":{"query":query,"limit":20}}).to_string();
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
        panic!("usage: managed_bench <daemon> <records> <samples> <metadata|real>");
    };
    let (count, samples): (usize, usize) = (count.parse().unwrap(), samples.parse().unwrap());
    assert!(count >= 20 && samples > 0 && matches!(mode.as_str(), "metadata" | "real"));
    let (fixture, endpoint) = fixture(count, mode == "real");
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
    if std::env::var_os("AIFS_BENCH_TAIL").is_some() {
        let tail = format!("message-{:07}.txt", count - 1);
        measure(&endpoint, "search", &tail, 1, samples).await;
    }
    measure(&endpoint, "stats", "", count, samples).await;
    if std::env::var_os("AIFS_BENCH_IDLE").is_some() {
        sleep(Duration::from_secs(19)).await;
    }
    if mode == "real" {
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
