# Dirscape plugin for Claude Code

Bundles:

* `skills/dirscape`: teaches Claude when and how to use `ds` instead of `find`, `ls -R`, `du`,
  `tree`, `Get-ChildItem -Recurse` (copy of `integrations/skills/dirscape/SKILL.md`; a test in
  `dirscape-agent` keeps the two identical).
* `mcpServers.dirscape`: runs `ds mcp` (stdio). Read-only tools by default.
* `hooks/hooks.json`: PreToolUse hook on Bash and PowerShell that runs `ds agent hook`. It only
  adds a suggestion; it never blocks. It stays silent until the `suggest_hook` option is turned
  on in `/config` (the plugin sets `CLAUDE_PLUGIN_OPTION_SUGGEST_HOOK`; `ds agent hook` reads it).

Requires `ds` on PATH (installed with Dirscape).

Try it locally: `claude --plugin-dir integrations/claude-plugin`, then `claude plugin validate
integrations/claude-plugin`.
