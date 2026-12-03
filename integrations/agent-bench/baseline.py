#!/usr/bin/env python3
"""Measure what agents read today: run the shell equivalents from questions.toml, record output
size and estimated tokens. `ds bench --agent` replaces this once `ds` exists.

  python baseline.py run --shell powershell --root 'A:\\dev' --estimate estimate.exe --out win.json
  python3 baseline.py run --shell bash --root /usr --estimate ./estimate --out linux.json
  python baseline.py report win.json linux.json --out agent-tokens-baseline.md

Rules: one command at a time, per-command timeout (default 60 s), the child tree is killed by PID
on timeout (never by name). Output of a timed-out command is whatever was written before the
kill, so its size and tokens are a lower bound.
"""
import argparse
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib


def kill_tree(proc):
    try:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"], capture_output=True)
        else:
            os.killpg(proc.pid, signal.SIGKILL)
    except Exception:
        pass
    try:
        proc.wait(timeout=10)
    except Exception:
        pass


def estimate(binary, path):
    out = subprocess.run([binary, path], capture_output=True, text=True).stdout.split()
    b, bt, wt, t = (int(x) for x in out[:4])
    return {"bytes": b, "byte_tokens": bt, "word_tokens": wt, "tokens": t}


def run_one(shell, cmd, timeout, est):
    tmp = tempfile.mkdtemp(prefix="dsbase-")
    outp = os.path.join(tmp, "out.txt")
    try:
        if shell == "powershell":
            script = os.path.join(tmp, "q.ps1")
            with open(script, "w", encoding="utf-8-sig") as f:
                f.write(cmd + "\n")
            argv = ["powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", script]
        else:
            argv = ["bash", "-c", cmd]
        t0 = time.monotonic()
        timed_out = False
        with open(outp, "wb") as fo:
            kw = {} if os.name == "nt" else {"start_new_session": True}
            proc = subprocess.Popen(argv, stdout=fo, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, **kw)
            try:
                proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                kill_tree(proc)
        elapsed = time.monotonic() - t0
        with open(outp, "rb") as f:
            data = f.read()
        lines = data.count(b"\n")
        e = estimate(est, outp)
        e.update({"seconds": round(elapsed, 1), "lines": lines, "timeout": timed_out,
                  "exit": None if timed_out else proc.returncode})
        return e
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def cmd_run(a):
    qs = tomllib.load(open(a.questions, "rb"))
    quote = (lambda r: "'" + r.replace("'", "''") + "'") if a.shell == "powershell" else shlex.quote
    rows = []
    for q in qs["question"]:
        cmd = q[a.shell].replace("{root}", quote(a.root))
        need = q.get("skip_if_missing")
        row = {"id": q["id"], "question": q["question"].replace("{root}", a.root), "shell": a.shell}
        if need and not shutil.which(need):
            row["skipped"] = f"{need} not installed"
        else:
            print(f"[{a.shell}] {q['id']} ...", flush=True)
            row.update(run_one(a.shell, cmd, a.timeout, a.estimate))
            print(f"    {row['bytes']} bytes, ~{row['tokens']} tokens, {row['seconds']} s"
                  f"{' TIMEOUT' if row['timeout'] else ''}", flush=True)
        rows.append(row)
    json.dump({"shell": a.shell, "root": a.root, "timeout": a.timeout, "platform": sys.platform,
               "rows": rows}, open(a.out, "w"), indent=1)


def fmt_bytes(n):
    for u in ("B", "KB", "MB", "GB"):
        if n < 1024 or u == "GB":
            return f"{n:.0f} {u}" if u == "B" else f"{n:.1f} {u}"
        n /= 1024


def cmd_report(a):
    out = ["# Agent token baseline (shell commands, before Dirscape)", "",
           "What an agent reads today when it answers each question with the usual shell commands. "
           "Tokens are estimates (`dirscape-agent` `tokens::estimate`: average of bytes/4 and a word-based count), "
           "good for ratios, not billing. A `TIMEOUT` row was killed at the limit; its bytes and tokens are what had been "
           "written by then, so the real cost is higher (a lower bound). PowerShell holds pipeline output until the pipeline ends, "
           "so a timed-out PowerShell row shows 0 B: no answer arrived inside the limit, not zero cost. An `exit 127` row means a tool "
           "in the pipeline is missing on that machine.", "",
           "`ds --agent` column: not measured yet (ds is not built). `ds bench --agent` writes "
           "`bench-results/agent-tokens.md` with the same questions once it is.", ""]
    for path in a.inputs:
        d = json.load(open(path))
        out += [f"## {d['shell']} on `{d['root']}` ({d['platform']}, timeout {d['timeout']} s per command)", "",
                "| Question | Output | ~Tokens (bytes/4, words, avg) | Lines | Seconds | Result |",
                "|---|---|---|---|---|---|"]
        tot_t = 0
        for r in d["rows"]:
            if "skipped" in r:
                out.append(f"| {r['question']} | | | | | skipped: {r['skipped']} |")
                continue
            res = "TIMEOUT" if r["timeout"] else ("ok" if r["exit"] == 0 else f"exit {r['exit']}")
            tot_t += r["tokens"]
            out.append(f"| {r['question']} | {fmt_bytes(r['bytes'])} | {r['byte_tokens']:,} / {r['word_tokens']:,} / "
                       f"{r['tokens']:,} | {r['lines']:,} | {r['seconds']} | {res} |")
        out += ["", f"Total (averaged estimate): about {tot_t:,} tokens for the questions that ran.", ""]
    open(a.out, "w", encoding="utf-8").write("\n".join(out) + "\n")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="c", required=True)
    r = sub.add_parser("run")
    r.add_argument("--shell", choices=["bash", "powershell"], required=True)
    r.add_argument("--root", required=True)
    r.add_argument("--timeout", type=int, default=60)
    r.add_argument("--estimate", required=True, help="path to the `estimate` example binary")
    r.add_argument("--questions", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "questions.toml"))
    r.add_argument("--out", required=True)
    r.set_defaults(f=cmd_run)
    p = sub.add_parser("report")
    p.add_argument("inputs", nargs="+")
    p.add_argument("--out", required=True)
    p.set_defaults(f=cmd_report)
    a = ap.parse_args()
    a.f(a)


if __name__ == "__main__":
    main()
