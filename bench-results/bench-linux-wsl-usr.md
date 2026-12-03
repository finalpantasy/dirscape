# Dirscape benchmark

2026-12-03T16:15:05Z on linux x86_64, Dirscape 0.1.0

Folder: `/usr`: 89017 entries, 3.8 GB on disk, scanner `LinuxStatx`, change feed `None`.

## Dirscape

| measure | result |
|---|---|
| cold index (best of 3) | 173 ms |
| warm launch (median of 5) | 64 ms |
| warm launch peak working set | 16.4 MB |
| idle working set added by the index | 24.5 MB |
| search p50 / p99 (all queries) | 911 us / 9.75 ms |

| query | matches | p50 | p99 | max | engine p50 |
|---|---:|---:|---:|---:|---:|
| `a` | 45044 | 2.04 ms | 11.0 ms | 11.0 ms | 1.99 ms |
| `readme` | 379 | 814 us | 6.55 ms | 6.55 ms | 770 us |
| `ext:rs` | 5 | 729 us | 23.8 ms | 23.8 ms | 721 us |
| `ext:md;txt` | 662 | 861 us | 7.67 ms | 7.67 ms | 818 us |
| `*.json` | 117 | 857 us | 5.24 ms | 5.24 ms | 787 us |
| `size:>1mb` | 926 | 915 us | 12.4 ms | 12.4 ms | 881 us |
| `modified:<7d` | 3552 | 958 us | 9.01 ms | 9.01 ms | 927 us |
| `path:src ext:rs` | 3 | 1.21 ms | 5.28 ms | 5.28 ms | 1.20 ms |
| `type:dir test` | 82 | 831 us | 19.3 ms | 19.3 ms | 787 us |
| `!ext:o !ext:obj test` | 1628 | 907 us | 7.18 ms | 7.18 ms | 845 us |

## Other tools

| tool | status | cold scan | search p50 | search p99 | peak memory | note |
|---|---|---:|---:|---:|---:|---|
| plocate/locate | skipped | - | - | - | - | neither plocate nor locate is installed |
| ncdu | skipped | - | - | - | - | ncdu is not installed (not on PATH) |
| dust | skipped | - | - | - | - | dust is not installed (not on PATH) |
| gdu | skipped | - | - | - | - | gdu is not installed (not on PATH) |
| du | ok | 723 ms | - | - | 14.6 MB | full scan of the folder; output discarded |

## Method

- All tools ran back to back on the same warm file cache; Dirscape ran first.
- Dirscape search numbers are in-process (engine + protocol); competitor numbers are whole-process times and include their start-up.
- Idle memory is this process's working set after indexing, minus its working set before.
