use super::*;
use std::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[cfg(windows)]
#[test]
fn complete_pipe_prefix_is_case_insensitive_without_double_prefixing() {
    for endpoint in [r"\\.\pipe\custom", r"\\.\PIPE\custom", r"\\.\PiPe\custom"] {
        assert_eq!(pipe_name(endpoint), endpoint);
    }
    assert_eq!(pipe_name("custom"), r"\\.\pipe\custom");
    assert_eq!(pipe_name(""), r"\\.\pipe\");
}

#[cfg(windows)]
#[tokio::test]
async fn owned_legacy_acl_requires_restart_but_remains_stoppable() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let fixture = Fixture::new("legacy-acl");
    let mut guard = IndexWriterGuard::acquire(&fixture.index).unwrap();
    let mut writer = FileIndexWriter::new(&mut guard);
    writer.set_root_path(fixture.path.clone());
    writer.save().unwrap();
    let state_path = fixture.path.join("state.json");
    let instance = ServiceInstanceGuard::acquire(&state_path).unwrap();
    let mut state = test_identity(guard.index_path());
    state.endpoint = fixture.path.file_name().unwrap().to_str().unwrap().into();
    write_state(&state_path, &state).unwrap();
    let before = fs::read(&state_path).unwrap();
    let endpoint = pipe_name(&state.endpoint);
    let mut pending = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&endpoint)
        .unwrap();
    let identity = service_identity(&state);
    let worker = tokio::spawn(async move {
        let _ownership = (guard, instance);
        loop {
            if pending.connect().await.is_err() {
                let _ = pending.disconnect();
                tokio::task::yield_now().await;
                continue;
            }
            let next = ServerOptions::new().create(&endpoint).unwrap();
            let mut connected = std::mem::replace(&mut pending, next);
            let Ok(line) = bounded_io::read_request(&mut connected).await else {
                continue;
            };
            let request = Request::from_json_line(&line).unwrap();
            let shutdown = request.method == "shutdown";
            let result = if shutdown {
                json!({"status":"shutting_down"})
            } else {
                json!({"status":"ok","service":identity})
            };
            bounded_io::write_response(
                &mut connected,
                &Response::success(request.id, result).to_json_line(),
            )
            .await
            .unwrap();
            if shutdown {
                break;
            }
        }
    });
    let started = service_start(
        &[
            fixture.index.to_str().unwrap().into(),
            "--endpoint".into(),
            state.endpoint.clone(),
        ],
        &state_path,
    )
    .await;
    let preserved = fs::read(&state_path);
    let active = ServiceCoordination::instance_active(&state_path);
    let stopped = service_stop(&state_path).await;
    worker.abort();
    let _ = worker.await;
    assert_eq!(started.exit_code, 1);
    assert!(
        started.stderr.contains("security upgrade required"),
        "{}",
        started.stderr
    );
    assert!(started.stderr.contains("stop/start"));
    assert_eq!(preserved.unwrap(), before);
    assert!(active.unwrap());
    assert_eq!(stopped.exit_code, 0, "{}", stopped.stderr);
    assert!(!state_path.exists());
    assert!(IndexWriterGuard::acquire(&fixture.index).is_ok());
}

#[test]
fn health_response_requires_structured_success_with_matching_id() {
    for line in [
        r#"{"id":2,"result":{"status":"ok"}}"#,
        r#"{"id":1,"error":{"message":"status: ok"}}"#,
        r#"{"id":1,"result":{"status":"ok"},"error":null}"#,
        r#"{"id":1,"result":"status: ok"}"#,
        r#"{"result":{"status":"ok"}}"#,
        "not json",
    ] {
        assert!(response_result(line).is_err(), "accepted {line}");
    }
    assert_eq!(
        response_result(r#"{"id":1,"result":{"status":"ok"}}"#).unwrap(),
        json!({"status":"ok"})
    );
}

#[test]
fn service_identity_checks_pid_index_endpoint_and_configuration() {
    let state = test_identity(Path::new("index.txt"));
    let identity = service_identity(&state);
    assert!(identity.get("watch").is_none());
    assert!(identity_matches(&identity, &state));
    for (field, changed) in [
        ("pid", json!(state.pid + 1)),
        ("index_path", json!("other-index.txt")),
        ("endpoint", json!("other-endpoint")),
        ("auto_refresh_seconds", json!(300)),
        ("watch", json!(true)),
        (
            "started_unix_seconds",
            json!(state.started_unix_seconds + 1),
        ),
        ("instance_id", json!("different-generation")),
    ] {
        let mut impostor = identity.clone();
        impostor[field] = changed;
        assert!(!identity_matches(&impostor, &state), "ignored {field}");
    }
    assert!(!identity_matches(&json!({"status":"ok"}), &state));
}

const TEST_BOUND: Duration = Duration::from_secs(3);

struct TestServer {
    incoming: mpsc::Sender<DuplexStream>,
    task: JoinHandle<io::Result<()>>,
}

impl managed_ipc::Listener for mpsc::Receiver<DuplexStream> {
    type Stream = DuplexStream;

    async fn accept(&mut self) -> io::Result<Self::Stream> {
        self.recv()
            .await
            .ok_or_else(|| io::ErrorKind::ConnectionAborted.into())
    }
}

impl TestServer {
    fn start(
        identity: &ServiceState,
        session: ManagedSession,
        instance: ServiceInstanceGuard,
    ) -> Self {
        let identity = identity.clone();
        let (incoming, mut connections) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let result = managed_ipc::serve(&identity, session, &mut connections).await;
            drop(instance);
            result
        });
        Self { incoming, task }
    }

    async fn connect(&self) -> DuplexStream {
        let (client, stream) = duplex(4096);
        self.incoming.send(stream).await.unwrap();
        client
    }

    async fn request(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let line = json!({"id": 17, "method": method, "params": params}).to_string();
        let response = timeout(TEST_BOUND, async {
            send_json_request(self.connect().await, &line)
                .await
                .unwrap()
        })
        .await
        .expect("request blocked");
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], 17);
        response
    }

    async fn shutdown(&self, identity: &ServiceState) {
        let request = json!({"service":service_identity(identity)});
        let reply = self.request("shutdown", request).await;
        assert_eq!(reply["result"]["status"], "shutting_down");
    }

    async fn wait(self) {
        timeout(TEST_BOUND, self.task)
            .await
            .expect("server did not shut down")
            .unwrap()
            .unwrap();
    }
}

impl Fixture {
    fn instance(&self) -> ServiceInstanceGuard {
        ServiceInstanceGuard::acquire(&self.path.join("state.json")).unwrap()
    }

    fn serve(&self) -> (ServiceState, TestServer) {
        let guard = IndexWriterGuard::acquire(&self.index).unwrap();
        let identity = test_identity(guard.index_path());
        let session = ManagedSession::new(guard, vec![], None, None);
        let server = TestServer::start(&identity, session, self.instance());
        (identity, server)
    }
}

#[tokio::test]
async fn managed_ping_reports_identity_without_changing_direct_ping() {
    let fixture = Fixture::new("identity");
    let (identity, server) = fixture.serve();
    assert_eq!(
        server.request("ping", json!({})).await["result"],
        json!({"status":"ok","service":service_identity(&identity)})
    );
    assert_eq!(
        handle_json_line(&fixture.index, r#"{"id":1,"method":"ping"}"#).result,
        Some(json!({"status":"ok"}))
    );
    server.shutdown(&identity).await;
    server.wait().await;
}

#[tokio::test]
async fn watch_status_is_disabled_for_direct_and_unwatched_managed_requests() {
    let fixture = Fixture::new("watch-disabled");
    let (identity, server) = fixture.serve();
    assert_eq!(
        handle_json_line(&fixture.index, r#"{"id":1,"method":"watch_status"}"#).result,
        Some(json!({"enabled":false}))
    );
    assert_eq!(
        server.request("watch_status", json!({})).await["result"]["enabled"],
        false
    );
    server.shutdown(&identity).await;
    server.wait().await;
}

#[tokio::test]
async fn targeted_shutdown_rejects_mismatched_identity_without_releasing_writer() {
    let fixture = Fixture::new("mismatch");
    let (identity, server) = fixture.serve();
    let mut target = service_identity(&identity);
    target["instance_id"] = json!("previous-generation-with-same-pid");
    let response = server.request("shutdown", json!({"service":target})).await;
    assert_eq!(response["error"]["message"], "service identity mismatch");
    assert!(IndexWriterGuard::acquire(&fixture.index).is_err());
    server.shutdown(&identity).await;
    server.wait().await;
}

#[tokio::test]
async fn valid_shutdown_is_honored_when_response_reader_disconnects() {
    let fixture = Fixture::new("disconnected-shutdown");
    let (identity, server) = fixture.serve();
    let mut client = server.connect().await;
    let request = format!(
        "{}\n",
        json!({"id":1,"method":"shutdown","params":{"service":service_identity(&identity)}})
    );
    client.write_all(request.as_bytes()).await.unwrap();
    drop(client);
    server.wait().await;
}

#[tokio::test]
async fn incomplete_managed_request_cannot_run_a_write_or_release_writer() {
    let fixture = Fixture::new("incomplete");
    {
        let mut guard = IndexWriterGuard::acquire(&fixture.index).unwrap();
        let mut store = FileIndexWriter::new(&mut guard);
        store.set_root_path(&fixture.path);
        store.set_scan_policy(ScanOptions::default());
        store.save().unwrap();
    }
    let before = fs::read(&fixture.index).unwrap();
    let (identity, server) = fixture.serve();
    let mut client = server.connect().await;
    client
        .write_all(b"{\"id\":1,\"method\":\"reindex\"}")
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    assert!(reply.is_empty());
    assert_eq!(fs::read(&fixture.index).unwrap(), before);
    assert!(IndexWriterGuard::acquire(&fixture.index).is_err());
    server.shutdown(&identity).await;
    server.wait().await;
}

const SCANS: [&str; 4] = ["refresh", "reindex", "index_status", "refresh_paths"];

struct BlockedWorker {
    started: oneshot::Receiver<std::thread::ThreadId>,
    release: std::sync::mpsc::Sender<()>,
}

impl Fixture {
    fn controlled(&self, seconds: Option<u64>) -> (ServiceState, ManagedSession, BlockedWorker) {
        let root = self.path.join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let policy = ScanOptions::default();
        let mut guard = IndexWriterGuard::acquire(&self.index).unwrap();
        let mut writer = FileIndexWriter::new(&mut guard);
        writer.use_binary_format();
        writer.set_root_path(&root);
        writer.set_scan_policy(policy.clone());
        writer.save().unwrap();
        fs::write(root.join("fresh"), b"new").unwrap();
        let mut identity = test_identity(guard.index_path());
        identity.auto_refresh_seconds = seconds;
        let scope = seconds.map(|_| AutoScope { root, policy });
        let mut session = ManagedSession::new(guard, vec![], seconds, scope);
        let (entered, started) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        session.before_next_job(move || {
            let _ = entered.send(std::thread::current().id());
            // A timeout is a test failure, not an alternative way to unblock the scan.
            gate.recv_timeout(Duration::from_secs(10))
                .expect("worker not released");
        });
        (identity, session, BlockedWorker { started, release })
    }

    fn assert_owned(&self, active: bool) {
        let state = self.path.join("state.json");
        assert_eq!(
            ServiceCoordination::instance_active(&state).unwrap(),
            active
        );
        assert_eq!(IndexWriterGuard::acquire(&self.index).is_err(), active);
    }
}

impl BlockedWorker {
    async fn wait(&mut self) {
        let thread = timeout(TEST_BOUND, &mut self.started)
            .await
            .expect("scan did not start")
            .unwrap();
        assert_ne!(thread, std::thread::current().id());
    }
}

impl TestServer {
    async fn start_scan(&self, method: &str) -> DuplexStream {
        let params = if method == "refresh_paths" {
            json!({"paths":["fresh"]})
        } else {
            json!({})
        };
        let mut client = self.connect().await;
        let line = format!("{}\n", json!({"id":1, "method":method, "params":params}));
        client.write_all(line.as_bytes()).await.unwrap();
        client
    }

    async fn assert_responsive(&self, identity: &ServiceState) {
        assert_eq!(
            self.request("ping", json!({})).await["result"]["service"],
            service_identity(identity)
        );
        assert_eq!(self.request("stats", json!({})).await["result"]["files"], 0);
        assert_eq!(
            self.request("search", json!({"query":"fresh"})).await["result"]["files"],
            json!([])
        );
        let status = self.request("refresh_status", json!({})).await;
        assert_eq!(
            status["result"]["enabled"],
            identity.auto_refresh_seconds.is_some()
        );
        let methods = self.request("methods", json!({})).await;
        assert!(
            methods["result"]["methods"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == "refresh_paths")
        );
        for method in SCANS {
            let reply = self.request(method, json!({"paths":["fresh"]})).await;
            assert_eq!(reply["error"]["message"], "index scan busy", "{method}");
        }
    }
}

async fn final_result(mut client: DuplexStream) -> serde_json::Value {
    let mut response = String::new();
    timeout(TEST_BOUND, client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response_result(&response).unwrap_or_else(|_| panic!("bad scan response: {response}"))
}

#[tokio::test(start_paused = true)]
async fn saturated_listener_resumes_after_a_client_disconnects() {
    let fixture = Fixture::new("capacity");
    let (identity, server) = fixture.serve();
    let mut idle = Vec::new();
    for _ in 0..managed_ipc::MAX_CONNECTIONS {
        idle.push(server.connect().await);
    }
    let mut queued = server.connect().await;
    queued
        .write_all(b"{\"id\":1,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), queued.read_u8())
            .await
            .is_err()
    );
    drop(idle.pop());
    assert_eq!(
        final_result(queued).await["service"],
        service_identity(&identity)
    );
    server.shutdown(&identity).await;
    server.wait().await;
}

#[tokio::test]
async fn each_manual_scan_keeps_reads_live_rejects_competitors_and_replies_after_completion() {
    for method in SCANS {
        let fixture = Fixture::new(method);
        let (identity, session, mut worker) = fixture.controlled(None);
        let server = TestServer::start(&identity, session, fixture.instance());
        assert_eq!(
            server.request("stats", json!({})).await["result"]["files"],
            0
        );
        let mut client = server.start_scan(method).await;
        worker.wait().await;
        let _idle = server.connect().await;
        server.assert_responsive(&identity).await;
        tokio::select! {
            biased;
            _ = client.read_u8() => panic!("early {method} reply or disconnect"),
            () = std::future::ready(()) => {}
        }
        worker.release.send(()).unwrap();
        assert_eq!(final_result(client).await["added"], 1, "{method}");
        let expected = usize::from(method != "index_status");
        assert_eq!(
            server.request("stats", json!({})).await["result"]["files"],
            expected
        );
        let search = server.request("search", json!({"query":"fresh"})).await;
        assert_eq!(
            search["result"]["files"].as_array().unwrap().len(),
            expected
        );
        server.shutdown(&identity).await;
        server.wait().await;
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_scan_keeps_ipc_live_and_shutdown_holds_both_locks_until_publication() {
    let fixture = Fixture::new("auto-drain");
    let (identity, session, mut worker) = fixture.controlled(Some(30));
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::time::resume();
    let server = TestServer::start(&identity, session, fixture.instance());
    worker.wait().await;
    server.assert_responsive(&identity).await;
    server.shutdown(&identity).await;
    assert!(!server.task.is_finished());
    fixture.assert_owned(true);
    worker.release.send(()).unwrap();
    server.wait().await;
    fixture.assert_owned(false);
    assert_eq!(
        FileIndexStore::open(&fixture.index).unwrap().file_count(),
        1
    );
}

#[tokio::test]
async fn shutdown_drains_manual_refresh_and_delivers_its_final_reply() {
    let fixture = Fixture::new("manual-drain");
    let (identity, session, mut worker) = fixture.controlled(None);
    let server = TestServer::start(&identity, session, fixture.instance());
    let client = server.start_scan("refresh").await;
    worker.wait().await;
    server.shutdown(&identity).await;
    assert!(!server.task.is_finished());
    fixture.assert_owned(true);
    worker.release.send(()).unwrap();
    assert_eq!(final_result(client).await["added"], 1);
    server.wait().await;
    fixture.assert_owned(false);
}

#[tokio::test]
async fn listener_error_and_disconnected_caller_do_not_detach_a_scan() {
    let fixture = Fixture::new("error-drain");
    let (identity, session, mut worker) = fixture.controlled(None);
    let server = TestServer::start(&identity, session, fixture.instance());
    let client = server.start_scan("refresh").await;
    worker.wait().await;
    drop(client);
    drop(server.incoming);
    tokio::task::yield_now().await;
    assert!(!server.task.is_finished());
    fixture.assert_owned(true);
    worker.release.send(()).unwrap();
    let err = timeout(TEST_BOUND, server.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    fixture.assert_owned(false);
    assert_eq!(
        FileIndexStore::open(&fixture.index).unwrap().file_count(),
        1
    );
}

pub(super) fn test_identity(index: &Path) -> ServiceState {
    ServiceState {
        endpoint: "test-endpoint".into(),
        pid: std::process::id(),
        index_path: index.to_owned(),
        started_unix_seconds: 1,
        auto_refresh_seconds: None,
        watch: false,
        instance_id: Some("test-generation".into()),
    }
}

#[test]
fn managed_generations_do_not_repeat_with_the_same_process_and_configuration() {
    let ids = (0..128)
        .map(|_| new_instance_id())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), 128);
}

#[tokio::test]
async fn transient_accept_errors_preserve_the_listener_and_next_request() {
    let mut calls = 0;
    let accepted = accept_with_retry(|| {
        calls += 1;
        std::future::ready(match calls {
            1 => Err(io::Error::from(io::ErrorKind::Interrupted)),
            2 => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
            _ => Ok("next-ping-connection"),
        })
    })
    .await
    .unwrap();
    assert_eq!(accepted, "next-ping-connection");
    assert_eq!(calls, 3);
    let error = accept_with_retry(|| {
        std::future::ready::<io::Result<()>>(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

struct Fixture {
    path: PathBuf,
    index: PathBuf,
}
impl Fixture {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "aifs-managed-private-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self {
            index: path.join("index.txt"),
            path,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}
