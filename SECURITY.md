# Security policy

## Supported versions

Only the latest release and the `main` branch receive security fixes.

## Reporting a vulnerability

Report privately through GitHub Security Advisories:
<https://github.com/finalpantasy/dirscape/security/advisories/new>

Do not open a public issue for a vulnerability. Include the version, your OS, steps to reproduce
and the impact you see. You should get a first reply within 7 days. Fixes are released first, then
the advisory is published with credit unless you ask otherwise.

## What counts

Examples in scope: a way to run a disk change without the plan and typed confirmation, a
destructive operation reachable through `ds mcp` or the agent hooks, path handling that deletes
or moves files outside what the user chose, privilege escalation through `dirscape-svc` or its
IPC channel.

Out of scope: problems that need an attacker who already has administrator or root access, and
issues in third-party dependencies with no effect on Dirscape (report those upstream).
