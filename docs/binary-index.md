# Binary block index v2

This format prioritizes selective filename queries and low retained memory. Use
`ai-file-search index <root> <new-file> --binary [--exclude-name <name>...]`.
Keep both generations outside the scanned tree, or the other index may appear
as a searchable file. Stop the owner first. Compare `stats` and sample `query`
results before starting the service on the new file. To revert, stop the service
and reopen the old file, refreshing it if necessary. Keep backups for older binaries.
The CLI, stdio, local IPC, and managed service use the same search semantics.

## Storage contract

For a full rebuild or compaction, a same-directory temporary file is synced and published
under the existing writer lock. Queries need no sidecar, memory mapping or
unsafe code. Windows watch mode can additionally publish an optional
[USN checkpoint](native-watch.md#windows-ntfs-restart-recovery).
Integers in the metadata and records use unsigned base-128 varints. Fixed-width
integers are little endian. Strings are byte-length-prefixed UTF-8.

1. The 16-byte signature is `AIFSBIN2`, byte `ff`, then `PAGE03` and LF. The original
   `PAGE02` layout is still readable. Its filters start at offset 16. For `PAGE03`,
   two independent commit slots precede the filter region at offset 12,288.
2. Each block of 512 ordered paths (last block may be short) has one 4096-byte
   filter. Groups of 64 filters form contiguous pages. Generation writes one
   page at a time, backfilling the reserved region without buffering all filters.
3. Contiguous data blocks follow. Each record stores the number of path bytes
   shared with its predecessor, the suffix length and bytes, file size and
   modified Unix seconds. The predecessor resets to empty at block boundaries.
   The common prefix may end within a multibyte character. Decode UTF-8 only
   after reconstructing the path. Limits: 1 MiB per path, 8 MiB per data block.
4. The directory contains the three Unicode version bytes, file count, total
   indexed bytes, a root presence byte and optional root, and a policy marker
   (0 unknown, otherwise one plus the number of exclusion strings) followed
   by those strings. Each block then contributes three u32 values: encoded
   length, data CRC32 and filter CRC32. Offsets are cumulative. The directory
   is limited to 16 MiB. Overflow and unrepresentable writes fail before replacement.
5. The final 16 bytes of the immutable base contain directory length and CRC32 (both u32) and
   `AIFSEND2`. Opening validates the directory and the resulting file extent.
   Stats do not validate the payload. Queries verify the pages and blocks
   they read. Full snapshot loads also check totals and strict path ordering.
   CRCs detect accidental damage, not intentional tampering. Use trusted local
   files and cooperative writers. Never edit a live file outside the writer protocol.

The [filter layout](../crates/indexer/src/binary/filter.rs) uses folded byte runs
and 2-, 3- and 6-byte windows of the basename. All set bits only identify a
candidate. The shared substring matcher checks reconstructed filenames in path
order and stops at the requested limit. Change the signature if the filter
layout or hashing changes. A different Unicode version disables block skipping
until the next rewrite. Short terms or saturated filters can still require
reading every block.

Each reader pins one committed generation. It caches up to 32 filter pages
(8 MiB), a first encoded data block up to 64 KiB, and the directory and scope.
Other pages are transient. Managed reads may overlap scans, so the working
set can include a warm cache alongside a full scan. Cache eviction occurs
after 15 idle seconds or on write completion. Full scans still use O(N) memory.

## Incremental updates

Send `refresh_paths` with just a `paths` array, or use `refresh-paths` on an
unowned index. Both use the same exclusive writer, saved absolute root and
known scan policy. Paths are normalized relative UTF-8 file names, delimited
by `/`. The portable subset excludes Windows reserved names and characters,
control characters, dot segments, links and reparse points. Use exact on-disk
spelling and a trusted tree. Concurrent directory replacement is not protected.
Missing and excluded files act as deletions. Other errors reject the batch.
Renames need both names. A change is detected by size or whole-second mtime,
not content. No change means no write. [Native watching](native-watch.md)
is opt-in with `service start <index> --watch`.

The writer checks only requested files and necessary ancestors. It looks up
the prior record in the journal or binary-searches the first paths of base
blocks. Later changes to a path supersede earlier ones. Each entry is a
length-prefixed path followed by a byte (0 deletion, 1 upsert) and, for an
upsert, size and mtime varints. New entries are appended and synced before
publishing a 48-byte slot at offset 4,096 or 8,192, alternating by generation,
then syncing again. Slots contain five little-endian u64 fields (generation,
base end, committed payload bytes, visible count, total size), followed by
CRC32 of the committed payload and CRC32 of the first 44 slot bytes. At
generation zero totals come from the base directory.

Readers validate the highest checksum-valid slot and copy its bounded payload.
Unpublished trailing bytes are ignored. Damage to a referenced payload fails
the read. A torn slot can leave the previous generation active. After a final
sync error reopen and verify state before retrying. This is not a power-loss
or hostile-writer guarantee. Queries suppress shadowed base paths before
applying the limit and merge the matching overlay in normalized order.
A full scan may also append its changes. Crossing 512 KiB or 4,096 journal
entries, upgrading a changed legacy index or changing Unicode versions requires
a full snapshot rewrite. Deleted path metadata can remain on disk until
compaction. Older executables do not support `PAGE03`.

Managed service scans and writes share a single blocking worker. Incoming
queries can finish against a complete older generation while publication is
in progress. After the write response the cache has been invalidated. A second
scan or update gets `index scan busy`; partial updates do not defer scheduled
full reconciliation. Shutdown stops intake and drains outstanding work.
There is no read/write overlap guarantee for manually launched IPC or stdio.

## Incremental measurements

Windows 11, i5-10400, local NTFS, Rust 1.96.0 release. Set
`$env:AIFS_BENCH_UPDATES = '1'` and run the benchmark below with
`10000 8 binary-real` and `1000000 40 binary`. The real fixture changes
one tail file per full refresh and validates the updated result. A simultaneous
client searches a known stable file. The window starts after submitting the
refresh frame and ends on receipt of its response. Only searches completed
inside that interval contribute to percentiles. The benchmark does not prove
how much time the worker spent scanning within that window.

- 10k real files, eight changed full refreshes: 33.2-45.5 ms per refresh,
  1,190 completed searches, per-window P95 0.290-0.343 ms. Eight explicit
  single-file updates: 5.221 ms median, 13.313 ms maximum.
- 1M synthetic records, one real file resized 40 times: 7.158 / 8.189 ms
  P50 / P95 per `refresh_paths`, including IPC and sync. Each response was
  checked by a subsequent search. File length grew 1,560 bytes, excluding
  commit-slot overwrites, flushes and filesystem write amplification.
  This is not a million-file directory scan or a random-update benchmark.

Performance varies with workload, storage and competing system load.

## Historical PAGE02 comparison

Windows 11, i5-10400, 32 GiB class, local NTFS, Rust 1.96.0 release. One fresh
managed child per format. The benchmark times named-pipe connect, request and
decoded response after readiness, not process startup or a cold OS page cache.
Synthetic v1 and v2 indices contain the same one million metadata records
named `group-NNNNN/Message-NNNNNNN.txt`. There is no million-file disk scan.
Each row after the first uses 40 samples, limit 20. Values are P50 / P95 in ms.

| Query | Text v1 | Binary v2 |
| --- | ---: | ---: |
| First common match (one sample) | 317.186 | 0.849 |
| First 20 common matches | 0.209 / 0.254 | 0.270 / 0.332 |
| Absent | 0.207 / 0.246 | 0.225 / 0.271 |
| Last filename | 263.940 / 310.661 | 0.221 / 0.306 |
| Stats | 0.189 / 0.266 | 0.178 / 0.243 |
| Distinct filenames across the index | 526.835 / 901.775 | 0.259 / 0.365 |

The first negative query read the remaining filter pages in 3.956 ms.
A separate 100-sample binary run yielded 0.397 ms P95 for distinct filenames,
0.305 ms for the last filename and 0.339-0.391 ms for the extra short queries.
Fixture sizes were 36,000,127 and 17,201,365 bytes. Compression depends on
path similarity, timestamps and file sizes. The synthetic text fixture writes
directly, while binary uses the guarded production writer; fixture build times
are not comparable.

Windows child peak / warm / 16-second idle working sets in MiB were
83.7 / 22.4 / 7.1 for v1 and 13.8 / 13.8 / 6.1 for v2. These are process
samples, not heap caps. A separate 10,000-real-file run (8 samples, timestamps
aligned with an initial refresh) measured median no-change status at 27.8 /
29.6 ms and explicit refresh at 37.0 / 41.4 ms (text / binary). Rebuilding
filters costs CPU. The opt-in format is not faster for every workload.
Results vary with system load, caches and the dataset. No cross-platform budget
or latency guarantee during a scan follows from these numbers.

```powershell
cargo build --release --workspace --locked --bins --examples
$env:AIFS_BENCH_TAIL = '1'
$env:AIFS_BENCH_MIX = '1'
$bench = '.\target\release\examples\managed_bench.exe'
$daemon = '.\target\release\ai-file-search-daemon.exe'
& $bench $daemon 1000000 40 metadata
& $bench $daemon 1000000 40 binary
& $bench $daemon 10000 8 real
& $bench $daemon 10000 8 binary-real
$env:AIFS_BENCH_SHORT = '1'
& $bench $daemon 1000000 100 binary
cargo test --release --locked -p ai-file-search-indexer --lib binary::filter::tests::tail_candidates -- --ignored --exact --nocapture
```

For working sets, set `AIFS_BENCH_IDLE=1` before running the 40-sample commands.
Sample the printed child PID with `Get-Process` after the mix row, then again
16 seconds later during the 19-second pause. Remove the variable for normal runs.
