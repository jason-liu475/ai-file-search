# Binary block index v2

This format prioritizes selective filename queries and low retained memory. Use
`ai-file-search index <root> <new-file> --binary [--exclude-name <name>...]`.
Keep both generations outside the scanned tree, or the other index may appear
as a searchable file. Stop the owner first. Compare `stats` and sample `query`
results before starting the service on the new file. To revert, stop the service
and reopen the old file, refreshing it if necessary. No automatic conversion.
The CLI, stdio, local IPC, and managed service use the same search semantics.

## Storage contract

One same-directory temporary file is flushed, synced and atomically published
under the existing writer lock. No sidecar, memory mapping or unsafe code.
Integers in the metadata and records use unsigned base-128 varints. Fixed-width
integers are little endian. Strings are byte-length-prefixed UTF-8.

1. The 16-byte signature is `AIFSBIN2`, byte `ff`, then `PAGE02` and LF.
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
5. The final 16 bytes contain directory length and CRC32 (both u32) and
   `AIFSEND2`. Opening validates the directory and the resulting file extent.
   Stats do not validate the payload. Queries verify the pages and blocks
   they read. Full snapshot loads also check totals and strict path ordering.
   CRCs detect accidental damage, not intentional tampering. Use trusted local
   files and cooperative writers. Do not modify an open snapshot in place.

The [filter layout](../crates/indexer/src/binary/filter.rs) uses folded byte runs
and 2-, 3- and 6-byte windows of the basename. All set bits only identify a
candidate. The shared substring matcher checks reconstructed filenames in path
order and stops at the requested limit. Change the signature if the filter
layout or hashing changes. A different Unicode version disables block skipping
until the next rewrite. Short terms or saturated filters can still require
reading every block.

The service holds one generation at a time. It retains up to 32 filter pages
(8 MiB), a first encoded data block up to 64 KiB, and the directory and scope.
Other pages are transient. Query data is discarded before scans or after 15
idle seconds at the next service-loop opportunity. Full status and refresh
still materialize records and run synchronously. Peak scan memory is O(N).

## Local comparison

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
