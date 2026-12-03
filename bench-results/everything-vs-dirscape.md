# Dirscape vs Everything: search from the command line

2026-12-03, Windows 11, folder `A:\dev` (4,613,067 entries). Both tools answered from a running index: `dirscape-svc run --console --root A:\dev` (user mode, no MFT) and Everything 1.4.1.1030. Whole-process wall time of `ds.exe` and `es.exe` 1.1.1.40, measured with `hyperfine -N --warmup 3 --runs 30`, 20 results per query. Match counts agreed: readme 5,759, config 5,831, ext:rs 428,106, node_modules 161. Other work kept the CPU at about 60% during the runs.

## Scoped to A:\dev

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `ds readme` | 14.7 ± 0.7 |  |  |
| `es readme` | 1111.2 ± 56.7 | +7442.0% | (75.4x slower) |
| `ds config` | 17.7 ± 1.0 | +20.2% |  |
| `es config` | 957.9 ± 90.2 | +6401.3% | (65.0x slower) |
| `ds ext:rs` | 19.9 ± 1.1 | +35.2% | (1.4x slower) |
| `es ext:rs` | 986.8 ± 84.1 | +6597.3% | (67.0x slower) |
| `ds node_modules` | 14.7 ± 0.8 | -0.3% |  |
| `es node_modules` | 1116.3 ± 264.9 | +7476.6% | (75.8x slower) |

## Everything without a folder filter (all drives)

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `es readme (all drives)` | 211.5 ± 8.2 |  |  |
| `es A:\dev\ readme (path in query)` | 3251.3 ± 188.1 | +1437.3% | (15.4x slower) |
| `es -get-result-count readme` | 119.2 ± 5.0 | -43.6% | (1.8x faster) |

Everything slows down a lot when a search is limited to one folder (`-path` or a path in the query). Even unscoped, `es.exe` took 120-210 ms per call, against 15-20 ms for `ds` scoped to the folder.
