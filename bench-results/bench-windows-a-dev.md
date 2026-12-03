# Dirscape benchmark

2026-12-03T16:32:42Z on windows x86_64, Dirscape 0.1.0

Folder: `A:\dev`: 4496938 entries, 1.7 TB on disk, scanner `Walk`, change feed `None`.

## Dirscape

| measure | result |
|---|---|
| cold index (best of 3) | 10.19 s |
| warm launch (median of 5) | 859 ms |
| warm launch peak working set | 561 MB |
| idle working set added by the index | 513 MB |
| search p50 / p99 (all queries) | 12.1 ms / 64.8 ms |

| query | matches | p50 | p99 | max | engine p50 |
|---|---:|---:|---:|---:|---:|
| `a` | 3040619 | 35.2 ms | 41.5 ms | 41.5 ms | 35.0 ms |
| `readme` | 5744 | 5.25 ms | 11.6 ms | 11.6 ms | 5.02 ms |
| `ext:rs` | 430293 | 11.0 ms | 12.7 ms | 12.7 ms | 10.9 ms |
| `ext:md;txt` | 57628 | 7.38 ms | 9.95 ms | 9.95 ms | 7.26 ms |
| `*.json` | 314825 | 22.8 ms | 36.1 ms | 36.1 ms | 22.5 ms |
| `size:>1mb` | 295905 | 12.9 ms | 17.0 ms | 17.0 ms | 12.7 ms |
| `modified:<7d` | 1736891 | 17.6 ms | 21.3 ms | 21.3 ms | 17.5 ms |
| `path:src ext:rs` | 314258 | 59.6 ms | 80.2 ms | 80.2 ms | 59.5 ms |
| `type:dir test` | 5947 | 4.66 ms | 8.59 ms | 8.59 ms | 4.40 ms |
| `!ext:o !ext:obj test` | 55213 | 7.46 ms | 24.5 ms | 24.5 ms | 7.12 ms |

## Other tools

| tool | status | cold scan | search p50 | search p99 | peak memory | note |
|---|---|---:|---:|---:|---:|---|
| Everything (es.exe) | skipped | - | - | - | - | es.exe not found (install Everything and its command-line tool) |
| WizTree | skipped | - | - | - | - | WizTree64.exe not found |

## Method

- All tools ran back to back on the same warm file cache; Dirscape ran first.
- Dirscape search numbers are in-process (engine + protocol); competitor numbers are whole-process times and include their start-up.
- Idle memory is this process's working set after indexing, minus its working set before.
