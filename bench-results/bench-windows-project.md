# Dirscape benchmark

2026-12-03T16:31:46Z on windows x86_64, Dirscape 0.1.0

Folder: `A:\dev\project` (one project folder, name removed): 174150 entries, 62.7 GB on disk, scanner `Walk`, change feed `None`.

## Dirscape

| measure | result |
|---|---|
| cold index (best of 3) | 333 ms |
| warm launch (median of 5) | 97 ms |
| warm launch peak working set | 32.4 MB |
| idle working set added by the index | 26.8 MB |
| search p50 / p99 (all queries) | 1.17 ms / 12.9 ms |

| query | matches | p50 | p99 | max | engine p50 |
|---|---:|---:|---:|---:|---:|
| `a` | 124599 | 3.69 ms | 8.67 ms | 8.67 ms | 3.60 ms |
| `readme` | 201 | 531 us | 2.26 ms | 2.26 ms | 436 us |
| `ext:rs` | 10975 | 1.24 ms | 12.9 ms | 12.9 ms | 1.16 ms |
| `ext:md;txt` | 1870 | 633 us | 5.14 ms | 5.14 ms | 566 us |
| `*.json` | 40037 | 4.43 ms | 15.0 ms | 15.0 ms | 4.22 ms |
| `size:>1mb` | 13640 | 922 us | 4.59 ms | 4.59 ms | 862 us |
| `modified:<7d` | 46683 | 1.19 ms | 3.22 ms | 3.22 ms | 1.12 ms |
| `path:src ext:rs` | 10331 | 2.69 ms | 20.9 ms | 20.9 ms | 2.60 ms |
| `type:dir test` | 182 | 490 us | 1.19 ms | 1.19 ms | 385 us |
| `!ext:o !ext:obj test` | 5238 | 943 us | 2.69 ms | 2.69 ms | 841 us |

## Method

- All tools ran back to back on the same warm file cache; Dirscape ran first.
- Dirscape search numbers are in-process (engine + protocol); competitor numbers are whole-process times and include their start-up.
- Idle memory is this process's working set after indexing, minus its working set before.
