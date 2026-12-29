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
  not all pending events. Windows can use the NTFS checkpoint below on restart.
  Other backends still rescan. Silent event loss (including changes
  through hard links or unsupported filesystems) may require explicit
  `refresh`. For periodic verification add `--auto-refresh-seconds 300`.
  Watch batches do not reset this timer.

## Backends

| OS | Event source | Behavior |
| --- | --- | --- |
| Windows | `ReadDirectoryChangesW` + NTFS USN | Two recursive overlapped reads separate file changes from directory moves. Each uses 64 KiB. Reports both rename paths and handles zero-byte overflow. USN supplements live tracking on restart. |
| Linux | `inotify` via `rustix` | One descriptor per watched directory, excluding configured names and links. Registers added subtrees before reconciliation. Rebuilds the map after moves out, removals or overflow. Watch limits apply. |
| macOS | `FSEvents` via `notify` | Recursive file events; coalesced rename or rescan hints trigger full reconciliation. |

## Windows NTFS restart recovery

No additional flag is required. Start the managed service with `--watch`.
The first reconciliation builds a directory-reference map (including empty
directories) in the existing scan. The optional adjacent file
`<index>.aifs-usn` contains the directory map, paths, scope, snapshot binding
and a journal position, not file contents. Treat it as private index metadata.
Its name and temporary publication namespace are reserved on Windows. Keep
the index in a trusted location. To discard the checkpoint, stop the service
and remove only its own checkpoint; the next launch rebuilds it.

After `ready: true`, check `watch_status`:

| Field | Meaning |
| --- | --- |
| `usn_replays` | 1 if this startup completed a USN replay instead of a tree walk; otherwise 0. |
| `usn_redacted` | The ordinary-user journal reader was selected. Records may omit names. |
| `usn_paths` | Distinct startup candidates sent to the incremental writer. May be zero. |
| `usn_startup_us` | Startup worker microseconds, excluding CLI launch, registration and IPC. |
| `usn_checkpoint` | Last recovery published a checkpoint. It is revalidated before each use. |
| `usn_fallback` | Last fallback or checkpoint failure category, e.g. `no checkpoint`, or null. |
| `usn_rotations` | Successful background checkpoint rotations since launch. |

The service opens the verified local NTFS journal read-only. It never enables
or deletes a journal and does not elevate. With volume read access, named V2
records identify individual files. If access is denied, the service attempts
the unprivileged reader. For nameless records it compares the affected parent
directory's direct files against the corresponding sorted binary index range.
Both modes discard unrelated parent references before decoding filenames.
The service does not persist unrelated volume records. File changes still use
size and whole-second mtime, not content or hashes.

The live watch is armed before capturing a fixed upper USN. Only after a
successful scan or replay does the writer publish that position by syncing
and replacing an adjacent temporary checkpoint. The format uses an eight-byte
`AIFSUSN1` signature, CRC32 of the following payload, a length-prefixed JSON
binding and binary directory entries (u64 reference, u32 UTF-8 byte length,
relative path). Integers are little endian. CRC32 detects accidents, not
tampering. A single writer is assumed. Later index appends are accepted only
when the original base and committed prefix still match. Live notifications
do not individually advance this position. Once per minute the worker checks
for a changed journal, an expired cursor or at least 8 MiB of USN advancement
and attempts a bounded catch-up when needed.

Full reconciliation is the fallback for unavailable or discontinuous journals,
unsupported volumes or record versions, changed directory topology, changed
scope, snapshot replacement, untrusted checkpoints and exceeded budgets. A
foreign signature is not overwritten. The index remains usable without a
checkpoint. Limits per attempt include 32 MiB and 1,024 journal reads, 500,000
directories in a 32 MiB checkpoint, 1,024 affected parents and 100,000 directory
entries in redacted mode, and 1,024 candidate paths or 1 MiB of candidate names.
Very wide parents can still require a full scan. Use scheduled reconciliation
for workloads with hard links, open writers or other changes not reliably
represented by the journal.

### Reproduce restart measurements

```powershell
$env:AIFS_REQUIRE_USN = '1'
cargo test --locked -p ai-file-search-platform --lib usn::tests::native_journal -- --ignored
cargo test --locked -p ai-file-search-daemon --test native_watch_tests usn::
cargo test --release --locked -p ai-file-search-daemon --test native_watch_tests usn::restart_latency_full_scan_vs_usn -- --ignored --exact --nocapture
```

Local Windows 11 NTFS, ordinary-user redacted journal, 10,000 real files
in 100 directories, ten offline size changes across ten directories. Seven
paired release runs alternate order, restoring the same baseline binary before
each start. Full runs omit the checkpoint. Each start verifies all file names
and sizes through IPC and again on disk after stop, outside the timed region.

| Mode | Median service start to ready | Range | Median startup worker |
| --- | ---: | ---: | ---: |
| Full scan plus checkpoint | 148.94 ms | 121.81-170.90 ms | 42.73 ms |
| USN replay plus checkpoint | 119.32 ms | 113.48-136.41 ms | 20.01 ms |

The CLI measurement includes process launch, discovery, IPC and client polling.
It is not a cold filesystem cache measurement or a million-file projection.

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
