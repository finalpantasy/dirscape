# Agent output: `ds --agent` vs the shell

What an agent reads, and how long it waits, for the same question answered with `ds --agent` and with the shell commands agents usually type. Questions: `integrations/agent-bench/questions.toml`. Regenerate with `ds bench --agent <folder>` on each OS.

## bash on `/usr` (linux, 60 s per command limit)

2026-12-03T22:04:35Z on linux x86_64, ds 0.1.0. First `ds` run (index build or load, not in the table): 0.03 s.

| Question | ds output | ds tokens | ds time | shell output | shell tokens | shell time | shell result | tokens saved |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| What are the largest folders under /usr? | 351 B | 98 | 0.02 s | 617 B | 199 | 9.50 s | ok | 2.0x |
| Find files with 'config' in the name under /usr. | 1,071 B | 334 | 0.02 s | 45,059 B | 14,672 | 3.35 s | ok | 43.9x |
| Which files under /usr are larger than 1 GB? | 172 B | 49 | 0.03 s | 0 B | 0 | 6.43 s | ok | 0.0x |
| What grew or appeared under /usr in the last 7 days? | 325 B | 87 | 0.02 s | 97,768 B | 32,515 | 6.89 s | ok | ds error (exit 4), not counted |
| Which files in /usr are duplicates (over 1 MB)? | 369 B | 110 | 0.03 s | 0 B | 0 | 60.0 s | TIMEOUT | shell: no answer in 60 s |
| List every node_modules and target folder under /usr with its size. | 240 B | 70 | 0.03 s | 161 B | 56 | 3.34 s | ok | 0.8x |
| What are the 20 most recently modified files under /usr? | 1,667 B | 547 | 0.03 s | 1,743 B | 548 | 6.51 s | ok | 1.0x |
| Summarize disk health: models, free space, SMART or wear, RAID state. | 286 B | 75 | 0.69 s | 1,662 B | 450 | 0.26 s | exit 127 | - |

Total over the 5 questions both sides answered: ds 1,098 tokens, shell 15,475 tokens, 14.1x fewer.

Commands:

- largest-folders: `ds top /usr --dirs -n 20 --agent`
  - note: The PowerShell form re-walks every subtree for every folder; it is what agents write, and it is quadratic.
- find-by-name: `ds search config --in /usr --files -n 20 --agent`
- files-over-1gb: `ds search size:>1gb --in /usr --files --sort size -n 20 --agent`
- grew-7-days: `ds diff --since 7d /usr -n 20 --agent`
  - note: Shell has no history, so it can only list recently modified files, not net growth.
- duplicates: `ds dupes /usr --min-size 1mb -n 20 --agent`
  - note: Hashes every file over 1 MB; ds groups by size first and hashes only candidates.
- node-modules-target: `ds search "(exact:node_modules | exact:target) type:dir" --in /usr --fields path,size --sort size -n 50 --agent`
- newest-20: `ds search type:file --in /usr --sort modified -n 20 --agent`
- disk-health: `ds disks --agent`
  - note: Windows PowerShell form is the fair baseline there; the bash form is Linux only.

Method:

- Tokens: average of bytes/4 and a word-based count (dirscape-agent tokens::estimate). Good for ratios, not billing.
- stdout and stderr are counted together. A timed-out command's tree was killed by PID; its bytes and tokens are what it had written by then, so its row is a lower bound.
- ds ran as a child process (start-up and index load included), after one unmeasured run. Shell commands are the untuned forms in questions.toml.

## powershell on `A:\dev` (windows, 60 s per command limit)

2026-12-03T21:42:43Z on windows x86_64, ds 0.1.0. First `ds` run (index build or load, not in the table): 0.67 s.

| Question | ds output | ds tokens | ds time | shell output | shell tokens | shell time | shell result | tokens saved |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| What are the largest folders under A:\dev? | 722 B | 211 | 0.59 s | 0 B | 0 | 60.3 s | TIMEOUT | shell: no answer in 60 s |
| Find files with 'config' in the name under A:\dev. | 1,126 B | 359 | 0.59 s | 513,972 B | 167,166 | 58.4 s | ok | 465.6x |
| Which files under A:\dev are larger than 1 GB? | 2,026 B | 641 | 0.79 s | 0 B | 0 | 60.5 s | TIMEOUT | shell: no answer in 60 s |
| What grew or appeared under A:\dev in the last 7 days? | 366 B | 101 | 0.71 s | 0 B | 0 | 60.6 s | TIMEOUT | ds error (exit 4), not counted |
| Which files in A:\dev are duplicates (over 1 MB)? | 203 B | 60 | 61.1 s | 0 B | 0 | 63.6 s | TIMEOUT | - |
| List every node_modules and target folder under A:\dev with its size. | 2,652 B | 846 | 2.02 s | 7,832 B | 2,372 | 60.6 s | TIMEOUT | >= 2.8x |
| What are the 20 most recently modified files under A:\dev? | 2,389 B | 743 | 0.87 s | 0 B | 0 | 60.7 s | TIMEOUT | shell: no answer in 60 s |
| Summarize disk health: models, free space, SMART or wear, RAID state. | 545 B | 155 | 1.54 s | 2,678 B | 610 | 1.71 s | ok | 3.9x |

Total over the 3 questions both sides answered: ds 1,360 tokens, shell at least 170,148 tokens, at least 125.1x fewer.

Commands:

- largest-folders: `ds top A:\dev --dirs -n 20 --agent`
  - note: The PowerShell form re-walks every subtree for every folder; it is what agents write, and it is quadratic.
- find-by-name: `ds search config --in A:\dev --files -n 20 --agent`
- files-over-1gb: `ds search size:>1gb --in A:\dev --files --sort size -n 20 --agent`
- grew-7-days: `ds diff --since 7d A:\dev -n 20 --agent`
  - note: Shell has no history, so it can only list recently modified files, not net growth.
- duplicates: `ds dupes A:\dev --min-size 1mb -n 20 --agent`
  - note: Hashes every file over 1 MB; ds groups by size first and hashes only candidates.
- node-modules-target: `ds search "(exact:node_modules | exact:target) type:dir" --in A:\dev --fields path,size --sort size -n 50 --agent`
- newest-20: `ds search type:file --in A:\dev --sort modified -n 20 --agent`
- disk-health: `ds disks --agent`
  - note: Windows PowerShell form is the fair baseline there; the bash form is Linux only.

Method:

- Tokens: average of bytes/4 and a word-based count (dirscape-agent tokens::estimate). Good for ratios, not billing.
- stdout and stderr are counted together. A timed-out command's tree was killed by PID; its bytes and tokens are what it had written by then, so its row is a lower bound.
- ds ran as a child process (start-up and index load included), after one unmeasured run. Shell commands are the untuned forms in questions.toml.

