# Native change tracking

Use a managed service with an existing binary index, a known exclusion policy
and a canonical absolute root. Keep the index and service state outside the
root when possible. The service filters its own artifacts even inside the tree.
Use a trusted local tree; links, network mounts and concurrent tree replacement
are not supported security boundaries.

```powershell
cargo build --release --workspace --locked
.\target\release\ai-file-search.exe index .\data .\data.aifs --binary --exclude-name .git
.\target\release\ai-file-search-daemon.exe service start .\data.aifs --watch
$service = .\target\release\ai-file-search-daemon.exe service status --json | ConvertFrom-Json
'{"id":1,"method":"watch_status","params":{}}' | .\target\release\ai-file-search-daemon.exe ipc-request $service.endpoint
.\target\release\ai-file-search-daemon.exe service stop
```

## Contract

- Watch mode is off by default. Stop and restart to change it. A requested
  watch that cannot register at startup fails instead of silently polling.
  Readiness waits up to 60 seconds for registration. The service can then
  answer queries against the saved generation while a background reconciliation
  catches up with offline changes. Wait for `watch_status.ready` before relying
  on that initial scan. This is eventual consistency, not a read-after-write
  guarantee for the latest filesystem operation.
- `service status --json` includes `watch: true` for a configured instance.
  The IPC method `watch_status` takes no arguments. When disabled (including
  direct IPC and stdio), it returns `{"enabled":false}`. Otherwise it reports
  `backend`, `active` (registration available), `ready` (reconciled),
  `pending_paths` and `rescan_pending` (queued, not in flight), successful
  `full_scans` and `batches`, `changed_paths` (added, removed or updated
  records), `errors` (failed jobs) and `last_error` (category cleared on
  success). Counters reset on restart and exclude manual and scheduled jobs.
- File events are hints, not metadata. The writer inspects the current paths
  with the same [incremental contract](binary-index.md#incremental-updates)
  as `refresh_paths`. An idle service dispatches immediately; during bursts
  a sorted set deduplicates paths using a 4 ms minimum interval between
  incremental batch starts. This is not a hard latency target. A batch is
  detached before work starts, so further events survive a concurrent scan.
  No-op batches neither write nor evict the query cache.
- Directory changes, ambiguous paths and reported overflows cause a full
  reconciliation. A fresh structural batch waits 35 ms to absorb related
  notifications. The mailbox collapses to one reconciliation above 1,024 paths
  or 256 KiB of path bytes. This bounds pending names, not native buffers,
  directory registrations or the O(N) full scan. Failed jobs retry after
  250 ms, doubling to 32 s. A failed listener is recreated before rescanning.
  A background root identity check every two seconds detects handles still
  following a moved root; it does not enumerate the tree.
- One writer serves manual, scheduled and watch jobs. A competing scan gets
  `index scan busy`; search remains available. Stop drains an in-flight job,
  not all pending events. Every watched restart performs a full reconciliation.
  No durable per-volume cursor is kept. Silent event loss (including changes
  through hard links or unsupported filesystems) may require explicit
  `refresh`. For periodic verification add `--auto-refresh-seconds 300`.
  Watch batches do not reset this timer.

## Backends

| OS | Event source | Behavior |
| --- | --- | --- |
| Windows | `ReadDirectoryChangesW` | Two recursive overlapped reads separate file changes from directory moves. Each uses 64 KiB. Reports both rename paths and handles zero-byte overflow. No NTFS USN journal replay or elevation. |
| Linux | `inotify` via `rustix` | One descriptor per watched directory, excluding configured names and links. Registers added subtrees before reconciliation. Rebuilds the map after moves out, removals or overflow. Watch limits apply. |
| macOS | `FSEvents` via `notify` | Recursive file events; coalesced rename or rescan hints trigger full reconciliation. |

## Verification and latency

```powershell
cargo test --locked -p ai-file-search-daemon --test native_watch_tests
cargo test --locked --release -p ai-file-search-daemon --test native_watch_tests watch_write_to_search_latency -- --ignored --exact --nocapture
$env:AIFS_WATCH_CONTINUOUS = '1'
cargo test --locked --release -p ai-file-search-daemon --test native_watch_tests watch_write_to_search_latency -- --ignored --exact --nocapture
```

Windows 11, local NTFS, release build, 20 sequential writes to one small
file in an otherwise empty fixture per run. Each sample begins before the
write and ends at the first named-pipe search reporting the expected size.
Numbers include client observation delay, IPC, scheduling and publication.

| Client | Earlier fixed 6 ms window P50 / P95 | Adaptive P50 / P95 |
| --- | --- | --- |
| Continuous IPC probes | 9.31 / 9.89 ms | 4.93 / 6.74 ms |
| Requests 2 ms sleep between probes | 31.12 / 32.20 ms | 15.93 / 16.15 ms |

Sleep granularity and probes waking the service can change the measured
latency. These runs are not large-tree, sustained-throughput or cross-platform
benchmarks.
