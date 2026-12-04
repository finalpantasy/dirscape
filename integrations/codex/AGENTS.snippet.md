## Dirscape (`ds`): file and disk-space questions

For "where is X", "what is using space", "what changed", "duplicates" and "disk health",
use `ds` instead of recursive `find`, `ls -R`, `du`, `tree`, `Get-ChildItem -Recurse`, `dir /s`
or `rg --files` over big folders. It answers from an index in milliseconds.

- Always add `--agent` (tab-separated, paths relative to the query root, default 20 rows,
  footer shows how to page: `--offset N`). Pick columns with `--fields name,size,mtime`.
- Largest folders: `ds top <path> --dirs --agent`. Largest files: `ds top <path> --files --agent`.
- Find by name: `ds search <name> --files --agent`. Filters: `ext:log size:>100mb modified:<7d`.
- What grew: `ds diff --since 7d <path> --agent`. Duplicates: `ds dupes <path> --agent`.
- Disks and health (read-only): `ds disks --agent`, `ds disk <id> --agent`.
- Moving many files: `ds organize <dir> --by type --agent` or `ds organize --plan moves.json --agent`
  previews; add `--apply --yes` only after the user agrees. `ds undo <id>` reverses the batch.
- Content search (text inside files) stays with `rg`. Do not run disk write tools
  (partition, format, RAID, erase) yourself; ask the user.
- Full guide: the `dirscape` skill (`~/.agents/skills/dirscape/SKILL.md`).
