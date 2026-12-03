# Agent token baseline (shell commands, before Dirscape)

What an agent reads today when it answers each question with the usual shell commands. Tokens are estimates (`dirscape-agent` `tokens::estimate`: average of bytes/4 and a word-based count), good for ratios, not billing. A `TIMEOUT` row was killed at the limit; its bytes and tokens are what had been written by then, so the real cost is higher (a lower bound). PowerShell holds pipeline output until the pipeline ends, so a timed-out PowerShell row shows 0 B: no answer arrived inside the limit, not zero cost. An `exit 127` row means a tool in the pipeline is missing on that machine.

`ds --agent` column: not measured yet (ds is not built). `ds bench --agent` writes `bench-results/agent-tokens.md` with the same questions once it is.

## powershell on `A:\dev` (win32, timeout 30 s per command)

| Question | Output | ~Tokens (bytes/4, words, avg) | Lines | Seconds | Result |
|---|---|---|---|---|---|
| What are the largest folders under A:\dev? | 0 B | 0 / 0 / 0 | 0 | 38.4 | TIMEOUT |
| Find files with 'config' in the name under A:\dev. | 0 B | 0 / 0 / 0 | 0 | 40.5 | TIMEOUT |
| Which files under A:\dev are larger than 1 GB? | 0 B | 0 / 0 / 0 | 0 | 33.7 | TIMEOUT |
| What grew or appeared under A:\dev in the last 7 days? | 0 B | 0 / 0 / 0 | 0 | 34.5 | TIMEOUT |
| Which files in A:\dev are duplicates (over 1 MB)? | 0 B | 0 / 0 / 0 | 0 | 34.0 | TIMEOUT |
| List every node_modules and target folder under A:\dev with its size. | 2 B | 1 / 0 / 1 | 1 | 33.4 | TIMEOUT |
| What are the 20 most recently modified files under A:\dev? | 0 B | 0 / 0 / 0 | 0 | 40.6 | TIMEOUT |
| Summarize disk health: models, free space, SMART or wear, RAID state. | | | | | skipped: lsblk not installed |

Total (averaged estimate): about 1 tokens for the questions that ran.

## powershell on `A:\dev\dirscape\integrations` (win32, timeout 30 s per command)

| Question | Output | ~Tokens (bytes/4, words, avg) | Lines | Seconds | Result |
|---|---|---|---|---|---|
| What are the largest folders under A:\dev\dirscape\integrations? | 732 B | 183 / 182 / 183 | 14 | 0.6 | ok |
| Find files with 'config' in the name under A:\dev\dirscape\integrations. | 56 B | 14 / 21 / 18 | 1 | 0.5 | ok |
| Which files under A:\dev\dirscape\integrations are larger than 1 GB? | 0 B | 0 / 0 / 0 | 0 | 0.5 | ok |
| What grew or appeared under A:\dev\dirscape\integrations in the last 7 days? | 1.1 KB | 277 / 346 / 312 | 14 | 0.5 | ok |
| Which files in A:\dev\dirscape\integrations are duplicates (over 1 MB)? | 0 B | 0 / 0 / 0 | 0 | 0.6 | ok |
| List every node_modules and target folder under A:\dev\dirscape\integrations with its size. | 0 B | 0 / 0 / 0 | 0 | 0.5 | ok |
| What are the 20 most recently modified files under A:\dev\dirscape\integrations? | 1.0 KB | 258 / 329 / 294 | 14 | 0.6 | ok |
| Summarize disk health: models, free space, SMART or wear, RAID state. | | | | | skipped: lsblk not installed |

Total (averaged estimate): about 807 tokens for the questions that ran.

## bash on `/usr` (linux, timeout 60 s per command)

| Question | Output | ~Tokens (bytes/4, words, avg) | Lines | Seconds | Result |
|---|---|---|---|---|---|
| What are the largest folders under /usr? | 617 B | 155 / 243 / 199 | 20 | 18.2 | ok |
| Find files with 'config' in the name under /usr. | 44.0 KB | 11,265 / 18,079 / 14,672 | 766 | 7.2 | ok |
| Which files under /usr are larger than 1 GB? | 0 B | 0 / 0 / 0 | 0 | 13.1 | ok |
| What grew or appeared under /usr in the last 7 days? | 92.9 KB | 23,794 / 39,518 / 31,656 | 1,172 | 14.0 | ok |
| Which files in /usr are duplicates (over 1 MB)? | 0 B | 0 / 0 / 0 | 0 | 60.1 | TIMEOUT |
| List every node_modules and target folder under /usr with its size. | 161 B | 41 / 70 / 56 | 2 | 11.3 | ok |
| What are the 20 most recently modified files under /usr? | 1.7 KB | 437 / 666 / 552 | 20 | 17.0 | ok |
| Summarize disk health: models, free space, SMART or wear, RAID state. | 1.7 KB | 428 / 500 / 464 | 33 | 0.4 | exit 127 |

Total (averaged estimate): about 47,599 tokens for the questions that ran.

