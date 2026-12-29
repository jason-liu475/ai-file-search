# AI File Search

AI File Search is a fast, safe, memory-conscious cross-platform local file search engine designed to become a reliable low-cost data entry point for AI tools.

The project starts with a Rust core and a CLI prototype before adding the desktop UI and AI-facing local API.

## Goals

- Fast local file-name search.
- Safe path handling and explicit permission boundaries.
- Low idle memory and CPU usage.
- Cross-platform architecture for Windows, macOS, and Linux.
- A local API that AI tools can use without bypassing user control.

## Current Status

Implemented prototype slices include the Rust core/scanner, in-memory, text and binary block stores, persisted scan exclusions, guarded index writers, safe snapshot publication, borrowed ordered metadata comparison, CLI commands, metadata JSON-RPC over stdio/local IPC, manual refresh/reindex/index status, and user-level service start/status/stop with bounded managed connections, instance ownership, and atomic advisory state.

The CLI and local daemon are usable for experiments. They are not yet a production desktop app or an authenticated AI data-access boundary.

The managed daemon runs scans on a single background worker. Reads continue on a committed snapshot during refresh. Use [native change tracking](docs/native-watch.md) with `service start <binary-index> --watch` to update files automatically. Scheduled full reconciliation is separately opt-in. Use `refresh_paths` for individual file changes on binary indices.

See the [automatic-refresh design](docs/superpowers/specs/2026-07-10-service-auto-refresh-design.md) and [implementation and local benchmark results](docs/superpowers/plans/2026-07-10-service-auto-refresh.md#local-release-measurements). Cross-platform performance budgets remain open.

## Quick Start

Generate a deterministic fixture dataset:

```bash
cargo run -p ai-file-search-cli -- fixture ./tmp-fixture 100
```

Run a scan/search benchmark over that dataset:

```bash
cargo run -p ai-file-search-cli -- bench ./tmp-fixture file-000042
```

Build a persistent index file:

```bash
cargo run -p ai-file-search-cli -- index ./tmp-fixture ./tmp-index.txt
```

For large indices, use the opt-in [binary block format](docs/binary-index.md). Stop the owning service first. Build a new file with the same root and exclusions to keep the old snapshot available for rollback:

```bash
cargo run --release -p ai-file-search-cli -- index ./tmp-fixture ./tmp-index.aifs --binary
cargo run --release -p ai-file-search-cli -- query ./tmp-index.aifs file-000042 --json
cargo run --release -p ai-file-search-daemon -- service start ./tmp-index.aifs
```

Readers and refresh operations detect the format from the file. Only an explicit `index` rebuild chooses a format. Omitting `--binary` when rebuilding creates text v1. Use the new binaries for v2 files.

### Update changed files

For a binary index with a known root and exclusions, pass only normalized root-relative file names (1 to 1,024 per batch, forward slashes). A missing file removes its record. For a rename include both names. Standalone example:

```bash
ai-file-search refresh-paths ./tmp-index.aifs docs/old.md docs/new.md --json
```

With a running service, send this single line to its IPC endpoint instead:

```json
{"id":1,"method":"refresh_paths","params":{"paths":["docs/old.md","docs/new.md"]}}
```

No file contents or caller-supplied metadata are accepted. The batch inherits the saved scope. Use a full refresh for directory changes, case-only renames, unsupported path spellings or missed events. This API is caller-driven. To receive native OS events automatically, start the managed service with `--watch`. The service still runs its optional full reconciliation even under a stream of partial updates.

Skip noisy directories by exact directory name while scanning:

```bash
cargo run -p ai-file-search-cli -- index ./my-repo ./repo-index.txt --exclude-name node_modules --exclude-name .git
```

Check pending index changes without rewriting the saved index:

```bash
cargo run -p ai-file-search-cli -- status ./tmp-fixture ./tmp-index.txt
```

Check pending index changes as JSON:

```bash
cargo run -p ai-file-search-cli -- status ./tmp-fixture ./tmp-index.txt --json
```

Read lightweight totals from the saved index without scanning the root:

```bash
cargo run -p ai-file-search-cli -- stats ./tmp-index.txt
```

Read lightweight totals as JSON:

```bash
cargo run -p ai-file-search-cli -- stats ./tmp-index.txt --json
```

Refresh a saved index after files change:

```bash
cargo run -p ai-file-search-cli -- refresh ./tmp-fixture ./tmp-index.txt
```

Query the saved index:

```bash
cargo run -p ai-file-search-cli -- query ./tmp-index.txt file-000042
```

Query with metadata as JSON for AI tools:

```bash
cargo run -p ai-file-search-cli -- query ./tmp-index.txt file-000042 --json
```

Run the lightweight JSON-RPC daemon over stdio:

```bash
cargo run -p ai-file-search-daemon -- stdio ./tmp-index.txt
```

Run the local IPC daemon for long-lived clients:

```bash
cargo run -p ai-file-search-daemon -- ipc ./tmp-index.txt aifs-search
```

Send one JSON-RPC request for local testing:

```bash
echo '{"id":1,"method":"stats","params":{}}' | cargo run -p ai-file-search-daemon -- stdio ./tmp-index.txt
```

Send the same request through the platform IPC transport:

```bash
echo '{"id":1,"method":"stats","params":{}}' | cargo run -p ai-file-search-daemon -- ipc-request aifs-search
```

Discover daemon JSON-RPC capabilities:

```bash
echo '{"id":1,"method":"methods","params":{}}' | cargo run -p ai-file-search-daemon -- ipc-request aifs-search
```

Run the daemon as a user-level background service:

```powershell
cargo run -p ai-file-search-daemon -- service start ./tmp-index.txt --auto-refresh-seconds 300
$service = cargo run -p ai-file-search-daemon -- service status --json | ConvertFrom-Json
'{"id":1,"method":"stats","params":{}}' | cargo run -p ai-file-search-daemon -- ipc-request $service.endpoint
'{"id":2,"method":"refresh_status","params":{}}' | cargo run -p ai-file-search-daemon -- ipc-request $service.endpoint
cargo run -p ai-file-search-daemon -- service stop
```

For one-shot search without saving an index:

```bash
cargo run -p ai-file-search-cli -- search ./tmp-fixture file-000042
```

## CLI Commands

```text
ai-file-search search <root> <query> [--exclude-name <name>...]
ai-file-search index <root> <index-file> [--exclude-name <name>...] [--binary]
ai-file-search refresh <root> <index-file> [--exclude-name <name>...]
ai-file-search refresh-paths <binary-index> <path>... [--json]
ai-file-search status <root> <index-file> [--exclude-name <name>...] [--json]
ai-file-search stats <index-file> [--json]
ai-file-search query <index-file> <query> [--json]
ai-file-search bench <root> <query> [--exclude-name <name>...]
ai-file-search fixture <root> <count>
ai-file-search-daemon stdio <index-file>
ai-file-search-daemon ipc <index-file> <endpoint>
ai-file-search-daemon ipc-request <endpoint> [json-line]
ai-file-search-daemon service start <index-file> [--endpoint <name>] [--auto-refresh-seconds <seconds>] [--watch]
ai-file-search-daemon service status [--json]
ai-file-search-daemon service stop
```

Current behavior:

- `search` scans a root directory and searches file names in memory.
- `index` explicitly rebuilds a local index with normalized relative paths, file sizes, modified times, canonical absolute root, and sorted/deduplicated scan exclusions. Rebuilding replaces old entries and is the explicit way to change root or exclusion scope.
- `refresh` rescans the root. Small changes to a journal-enabled binary index can be appended; other cases publish a full snapshot.
- `refresh-paths` inspects only specified relative files. `scanned_files` counts distinct paths including deleted, missing and excluded inputs. No change means no publication.
- `status` rescans a root directory and reports added, updated, removed, and unchanged counts without rewriting the saved index, with optional JSON output.
- `stats` reads a saved index and reports file count and total indexed bytes without scanning the root directory, with optional JSON output.
- `query` searches a previously saved index file, with optional JSON output that includes path, file size, and modified time metadata.
- `bench` reports file count, match count, scan time, and search time.
- `fixture` creates deterministic files for repeatable local benchmarks.
- `ai-file-search-daemon stdio` keeps a process alive and serves newline-delimited JSON-RPC over stdin/stdout for lightweight AI-tool integration.
- `ai-file-search-daemon ipc` serves the same JSON-RPC protocol over Windows Named Pipe or Unix Domain Socket for local long-lived clients.
- `ai-file-search-daemon ipc-request` sends one newline-delimited JSON-RPC request to a local IPC endpoint, either from stdin or the optional command argument.
- `ai-file-search-daemon service start/status/stop` manages a user-level background daemon over the platform IPC transport.
- Managed Windows pipes apply a protected current-process-user DACL at creation for every instance, reject remote clients, and reserve the first instance. The default resolves to `aifs-service-<user-SID>`; explicit pipe names are unchanged and full local prefixes are case-insensitive. Reusing an existing instance also validates its actual descriptor; an older/default DACL requires stop/start, without changing a live endpoint's ACL. Stop remains available for the older owned instance. Use the endpoint reported in service state/status, not the unresolved default label.
- Managed Unix endpoints use an owned private `0700` directory and `0600` socket. The default uses a validated absolute `XDG_RUNTIME_DIR` when supplied, otherwise a private per-user temporary runtime directory, with a state-path-derived socket name. Custom endpoints must be absolute and have an existing private owned parent. Unsafe existing directories are rejected, not repaired by changing their permissions.
- Unix endpoint ownership uses a persistent adjacent lock and socket device/inode/state-owner record. Stale recovery requires the recorded socket and canonical state owner to match, ownership to be available and a definitive connection refusal. Live, unknown, timed-out, unrecorded, replaced, non-socket and linked paths are not deleted. Keep the lock file after exit; a gracefully removed endpoint can be rebound by a different state owner without replacing the lock.
- Managed connections accept one newline-terminated UTF-8 request (at most 64 KiB including newline), write one response, then close. Read and response-write deadlines are each 5 seconds; idle, trickling, oversized, malformed, and disconnected clients do not stop the managed server. Reconnect for the next request. Stdio keeps its multi-request behavior; manually started `ipc` retains its separate legacy transport semantics.
- Service-management health/shutdown transactions have a 5-second total connect/write/read budget and a 1 MiB response cap. Health uses parsed response identity, not string matching. The startup readiness loop has a 2-second total budget (60 seconds with `--watch` for recursive registration); timeouts or identity mismatches never authorize replacement of a live instance.
- Persistent `<state-filename>.startup.lock` and `<state-filename>.instance.lock` distinguish coordinated state transitions from the child lifetime. Do not unlink these files to clear contention. Matching index/endpoint/interval/watch mode returns the existing instance; changing configuration requires stop/start. CLI stop verifies the persisted child-generated `instance_id` and startup timestamp, waits for instance/index release and removes only matching state, never killing a saved PID. Legacy state without `instance_id` remains readable but cannot claim a newer managed instance by PID alone.
- `service status --json` reports `running`, `stopped`, `starting`, `unresponsive`, `stale`, or `error`. Malformed/unreadable state is an explicit error. State files have a 64 KiB serialized limit and are exclusively created, flushed/synced and atomically replaced; failed publication preserves old bytes and reaps only the newly spawned child.
- `--watch` uses a binary index with a known policy and absolute root. It registers before serving, then reconciles offline changes. Wait for `watch_status.ready` before depending on the initial reconciliation. It can be combined with `--auto-refresh-seconds`.
- On Windows NTFS, [USN catch-up](docs/native-watch.md#windows-ntfs-restart-recovery) automatically replays offline changes when a valid checkpoint and journal are available. Otherwise the service rescans the tree. No extra flag or elevation is required.
- `--auto-refresh-seconds` accepts `30..=86400`. The first attempt waits one period after binding. Each automatic success or failure and each successful manual `refresh`/`reindex` starts a new full wait from completion. Missed intervals do not accumulate. Stop and restart to change the interval or omit it to disable scheduling.
- `ai-file-search-daemon service start` requires an index file with stored root metadata; `index_status`, `refresh`, and `reindex` reject explicit roots that differ from that stored root.
- `--exclude-name <name>` can be repeated on scanning commands to skip directories with an exact file name match, such as `node_modules`, `.git`, or `target`.
- For indices built by this version, `refresh`/`status` and JSON-RPC `refresh`/`reindex`/`index_status` inherit stored exclusions when omitted. Explicit exclusions must match the stored set; a mismatch fails before scanning or rewriting the index. Stop any service before explicitly rebuilding its index.
- Legacy indices without a policy marker keep their previous manual default/explicit-exclusion behavior. Manual refresh does not guess or confirm their original policy. Configured auto-refresh startup requires a known policy and an absolute, resolvable directory root; rebuild legacy indices with the intended exclusions before opting in.
- CLI `index`/`refresh`/`refresh-paths` and direct/stdio RPC writes acquire one nonblocking writer lock before opening or scanning. Manual IPC and managed service processes hold it for their entire lifetime and reuse it for their own refresh requests. External writes fail with `index is busy`; query/stat/status reads do not acquire this lock. Send refresh to the owning service or stop it before using CLI writes.
- `<index-filename>.lock` remains beside the index after exit. Do not delete it to clear contention: the OS releases ownership when the process exits. Scanning excludes this index, its lock and its adjacent `.<index-filename>.aifs-tmp-*` publication namespace, not arbitrary `.tmp` files.
- Full snapshot save streams into an exclusively created same-directory temporary file, flushes/syncs/closes it, then replaces the destination without deleting the old index first. A failure before replacement preserves the old bytes and cleans only this attempt's temporary file. A crash can leave a reserved temporary artifact; it is not indexed or reused.
- Managed RPC scans also exclude the actual service-state file, its startup/instance locks, the Unix endpoint ownership lock, and each artifact's adjacent `.<filename>.aifs-tmp-*` publication namespace, including a relative `AIFS_SERVICE_STATE` resolved at startup and explicitly forwarded to the child. This is path-scoped, not a generic `service-state.json` or `.tmp` filter. Direct/stdio/manual IPC calls have no managed-state context and do not guess which user files to hide.
- Automatic refresh rechecks the configured root and saved exclusions, scans once, and publishes only changed metadata. Failed attempts retain the last successful index. Manual `refresh`/`reindex` publish even with zero changes. `index_status` scans without publishing. A path containing LF or ending in CR cannot round-trip in v1 and prevents publication.

## JSON-RPC Methods

The daemon serves newline-delimited JSON-RPC-like requests over stdio and platform IPC:

```text
methods  -> returns protocol version and available method names
ping     -> returns {"status":"ok"}
refresh_status -> no params; reports automatic attempts without opening the index or scanning
watch_status   -> no params; reports native registration, readiness, queue and update counters
index_status -> params {"root":"optional with stored root metadata (if supplied, must match); otherwise required","exclude_names":["optional"]}; returns needs_refresh and change counts without saving
refresh  -> params {"root":"optional; must match stored root","exclude_names":["optional"]}
refresh_paths -> params {"paths":["relative/file"]}; binary only, no root or policy overrides
reindex  -> alias of refresh
stats    -> returns saved-index file and byte totals
search   -> params {"query":"string","limit":20}
shutdown -> asks the daemon to stop
```

Managed `ping` adds `result.service` with PID, index path, endpoint, configured interval, startup timestamp and `instance_id`. The service CLI verifies it against advisory state. Managed `shutdown` optionally accepts that identity as `params.service` and rejects a mismatched target, including a previous instance generation with the same PID/configuration. The generation identifier is not an authentication secret or protection from arbitrary same-user code. Direct/stdio/manual IPC ping remains unchanged.

`refresh_status` returns `{"enabled":false}` outside a configured managed service. Otherwise it reports `enabled`, `auto_refresh_seconds`, `outcome` (`never`, `updated`, `unchanged` or `failed`), `last_attempt_unix_seconds`, `last_success_unix_seconds`, `summary` and a bounded `error` category. Missing values are null. Only automatic attempts update the record. Restarting clears it.

## Managed Read Performance

- Binary v2 reads the directory for stats and startup, then reads verified filter pages and candidate blocks on demand. The service retains at most 8 MiB of filter pages and a first block of up to 64 KiB, plus the block directory and scan settings. The bounded change journal is merged in path order. Reads can reuse their snapshot during a scan. The managed service invalidates it before responding to a completed write or after 15 idle seconds.
- Text v1 reads reuse a sorted snapshot up to an estimated 16 MiB of heap. After 15 seconds without a query it is dropped at the next service-loop opportunity. Each read checks index metadata for ordinary external changes. This does not support noncooperating writers.
- Above the budget, retain global totals, up to 1,024 leading records (256 KiB of paths), and a 256 KiB table of three-byte filename fragments. A missing fragment proves no match. The ordered prefix can answer only a complete requested page. All other searches load the full index. Short queries and common fragments may require that fallback.
- The budget limits retained data, not peak process memory. The [format notes and local measurements](docs/binary-index.md) include directory layout, trade-offs and benchmark reproduction. Use `metadata` and `binary` for synthetic indices, or `real` and `binary-real` for actual file trees.

```powershell
cargo build --release --workspace --locked --bins --examples
$env:AIFS_BENCH_TAIL = '1'
$env:AIFS_BENCH_MIX = '1'
.\target\release\examples\managed_bench.exe .\target\release\ai-file-search-daemon.exe 1000000 40 binary
```

## MVP Limitations

- Both formats use a single local snapshot; binary v2 is opt-in. Sparse and short matches may still require many blocks.
- Search is file-name substring search only.
- Native [file watching](docs/native-watch.md) is opt-in for Windows, Linux and macOS. It is eventually consistent. Directory changes and overflow can trigger full reconciliation; `index_status` and `refresh` still enumerate the entire root.
- `index_status` is a full scan. Calling it and then `refresh` performs two scans. Use `refresh_status` for the latest automatic outcome.
- Legacy scan policy is unknown until an explicit rebuild. Older readers can query new metadata, but older writers drop policy records; do not mix old and new writers. Malformed or unsupported policy metadata is rejected without changing the file.
- Full scans and parsed indices still use O(N) metadata memory. Loading reuses one line buffer, save streams borrowed records, and CLI/RPC refresh comparison merges ordered borrowed records without cloning the saved snapshot or constructing extra path maps. Parsed metadata, candidate scan records and the longest input record still contribute to peak memory. Actual process-memory, latency and cross-platform performance budgets have not been validated.
- `stats` reads the binary directory without decoding records. Text snapshots require a full parse on a cold read or outside the managed service.
- Writer locking resolves existing index paths and canonical parents of new paths, including supported relative/absolute and parent-symlink aliases. Hard-link index aliases, older/noncooperating writers, network-filesystem guarantees, and hostile directories are unsupported. Keep index/state/endpoint files in a trusted user-controlled directory; a cooperative lock is not authorization.
- New Unix lock/publication files request mode `0600`; Windows files inherit the destination directory ACL. No custom Windows file ACL or preservation of an old file-specific ACL is promised. Native Windows/Linux/macOS tests cover normal publication, writer contention and concurrent readers; physical power-loss durability is not tested.
- OS service installation, start-on-login, per-application authentication and read-only AI-client authorization are not implemented yet. Endpoint ACLs/private directories separate ordinary OS users; arbitrary code running as the same user and privileged administrators are outside that boundary. Keep index/state directories trusted.
- Managed transports retain a pending Windows instance or Unix listener. The small `ai-file-search-platform` crate is the reviewed Windows native-API boundary; all existing application crates retain `unsafe_code = forbid`. Legacy manual `ipc` has not received the managed access-control/lifecycle guarantees. [Native CI at `2fddc8e`](https://github.com/jason-liu475/ai-file-search/actions/runs/36713628366) passed formatting, strict Clippy and workspace tests on Windows (315), Linux (347) and macOS (346). These functional results are not performance budgets or foreign-account/remote-network access-denial tests.
- Managed service: up to 32 concurrent clients and one scan or update. A competing scan receives `index scan busy`; retry after the active job completes. Shutdown drains the active job before releasing ownership. A single expensive read can still delay other reads. Standalone stdio and manual IPC remain synchronous. Frame limits do not cap metadata or search-response allocations.
- Content indexing is not implemented yet.
- Desktop UI and a production-safe AI authorization profile are planned after the CLI/core path is stable; the prototype local JSON-RPC API already exists.

## Development

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

Apache-2.0. See [LICENSE](LICENSE).
