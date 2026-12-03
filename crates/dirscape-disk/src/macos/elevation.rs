//! Getting administrator rights on macOS: one authorization dialog per plan.
//!
//! [`OsascriptElevation`] writes the plan's commands into one shell script and runs it through
//! `osascript -e 'do shell script "..." with administrator privileges'`, so the user sees a single
//! system password prompt for the whole plan, not one per command. The script runs each command
//! in order, stops at the first failure, and prints each command's exit status, stdout and stderr
//! between marker lines that carry a per-run nonce, so output text cannot forge a result.
//!
//! The pieces are pure and tested on any OS: [`build_script`], [`applescript_for`] and
//! [`parse_results`]. Only [`OsascriptElevation::run_elevated`] spawns anything, and only through
//! the [`CommandRunner`] it is given.

use crate::actionlog::now_unix_ms;
use crate::error::{DiskError, Result};
use crate::runner::{
    AlreadyElevated, CommandOutput, CommandResult, CommandRunner, CommandSpec, Elevation,
};

/// Single-quote `s` for `/bin/sh`.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn sh_command(c: &CommandSpec) -> String {
    let mut line = sh_quote(&c.program);
    for a in &c.args {
        line.push(' ');
        line.push_str(&sh_quote(a));
    }
    line
}

/// The shell script that runs `commands` in order. Each command's output goes to temp files that
/// are printed between `@@DSK<nonce> ...` markers; the script always exits 0 so `osascript`
/// returns what was printed even when a command failed.
pub fn build_script(commands: &[CommandSpec], nonce: &str) -> String {
    let mut s = String::new();
    s.push_str("PATH=/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin\nexport PATH\n");
    s.push_str("t=$(/usr/bin/mktemp -d -t dirscape) || exit 99\n");
    s.push_str("trap '/bin/rm -rf \"$t\"' EXIT\n");
    for (i, c) in commands.iter().enumerate() {
        let line = sh_command(c);
        let run = match &c.stdin {
            Some(input) => format!("printf '%s' {} | {line}", sh_quote(input)),
            None => format!("{line} < /dev/null"),
        };
        s.push_str(&format!(
            "{run} > \"$t/out\" 2> \"$t/err\"\nrc=$?\n\
             echo \"@@DSK{nonce} exit {i} $rc\"\n\
             echo '@@DSK{nonce} stdout {i}'\n/bin/cat \"$t/out\"\n\
             echo '@@DSK{nonce} stderr {i}'\n/bin/cat \"$t/err\"\n\
             echo '@@DSK{nonce} end {i}'\n\
             if [ \"$rc\" -ne 0 ]; then exit 0; fi\n"
        ));
    }
    s.push_str("exit 0\n");
    s
}

/// `do shell script "<script>" with administrator privileges`, with the script escaped for an
/// AppleScript string literal.
pub fn applescript_for(script: &str) -> String {
    let mut esc = String::with_capacity(script.len() + 16);
    for ch in script.chars() {
        match ch {
            '\\' => esc.push_str("\\\\"),
            '"' => esc.push_str("\\\""),
            '\n' => esc.push_str("\\n"),
            '\r' => esc.push_str("\\r"),
            '\t' => esc.push_str("\\t"),
            c => esc.push(c),
        }
    }
    format!("do shell script \"{esc}\" with administrator privileges")
}

/// Decode the script's output into per-command results. A command without an `end` marker (the
/// script was cut off) comes back failed with an explanation; commands after a failure are absent.
pub fn parse_results(commands: &[CommandSpec], nonce: &str, stdout: &str) -> Vec<CommandResult> {
    // `do shell script` turns line feeds into carriage returns.
    let text = stdout.replace("\r\n", "\n").replace('\r', "\n");
    let tag = format!("@@DSK{nonce} ");
    #[derive(PartialEq)]
    enum Sect {
        None,
        Out,
        Err,
    }
    let mut results: Vec<CommandResult> = Vec::new();
    let mut cur: Option<(usize, Option<i32>, String, String)> = None;
    let mut sect = Sect::None;
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix(&tag) {
            let mut it = rest.splitn(2, ' ');
            let kind = it.next().unwrap_or("");
            let arg = it.next().unwrap_or("");
            match kind {
                "exit" => {
                    // `exit <index> <status>`
                    let mut f = arg.split_whitespace();
                    let idx = f.next().and_then(|i| i.parse::<usize>().ok()).unwrap_or(usize::MAX);
                    let rc = f.next().and_then(|r| r.parse::<i32>().ok());
                    cur = Some((idx, rc, String::new(), String::new()));
                    sect = Sect::None;
                }
                "stdout" => sect = Sect::Out,
                "stderr" => sect = Sect::Err,
                "end" => {
                    if let Some((idx, rc, out, err)) = cur.take()
                        && let Some(c) = commands.get(idx)
                    {
                        results.push(CommandResult {
                            command: c.clone(),
                            output: CommandOutput {
                                status: rc,
                                stdout: out.trim_end_matches('\n').to_string(),
                                stderr: err.trim_end_matches('\n').to_string(),
                            },
                        });
                    }
                    sect = Sect::None;
                }
                _ => {}
            }
            continue;
        }
        if let Some((_, _, out, err)) = cur.as_mut() {
            match sect {
                Sect::Out => {
                    out.push_str(line);
                    out.push('\n');
                }
                Sect::Err => {
                    err.push_str(line);
                    err.push('\n');
                }
                Sect::None => {}
            }
        }
    }
    // A command that started but never finished: report it as failed.
    if let Some((idx, rc, out, err)) = cur
        && let Some(c) = commands.get(idx)
    {
        let mut err = err;
        err.push_str("the elevated script ended before this command finished");
        results.push(CommandResult {
            command: c.clone(),
            output: CommandOutput {
                status: rc.filter(|r| *r != 0).or(Some(-1)),
                stdout: out,
                stderr: err,
            },
        });
    }
    results
}

/// A run nonce nobody can predict well enough to forge: clock plus process id plus a counter.
fn nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}{:x}{:x}",
        now_unix_ms(),
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Runs a plan's commands behind one macOS administrator prompt.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsascriptElevation;

impl Elevation for OsascriptElevation {
    fn run_elevated(
        &self,
        commands: &[CommandSpec],
        runner: &dyn CommandRunner,
    ) -> Result<Vec<CommandResult>> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let nonce = nonce();
        let script = build_script(commands, &nonce);
        let spec = CommandSpec::new("osascript", ["-e", applescript_for(&script).as_str()]);
        let out = runner.run(&spec)?;
        if !out.success() {
            let err = out.stderr.trim();
            if err.contains("-128") || err.to_ascii_lowercase().contains("user canceled") {
                return Err(DiskError::Elevation("the administrator prompt was cancelled".into()));
            }
            // A failure of the script itself (as opposed to one of its commands).
            if !out.stdout.contains(&format!("@@DSK{nonce} ")) {
                return Err(DiskError::Elevation(if err.is_empty() {
                    format!("osascript exited with status {:?}", out.status)
                } else {
                    err.to_string()
                }));
            }
        }
        let results = parse_results(commands, &nonce, &out.stdout);
        if results.is_empty() {
            return Err(DiskError::Elevation(
                "the elevated script returned nothing; no command is known to have run".into(),
            ));
        }
        Ok(results)
    }
}

/// Root already (the helper itself): run directly. Otherwise the `osascript` prompt.
pub fn default_elevation() -> Box<dyn Elevation> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        Box::new(AlreadyElevated)
    } else {
        Box::new(OsascriptElevation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RecordingRunner;

    fn specs() -> Vec<CommandSpec> {
        vec![
            CommandSpec::new("diskutil", ["rename", "disk2s2", "it's \"mine\""]),
            CommandSpec::new("diskutil", ["unmount", "disk2s2"]),
        ]
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        let script = build_script(&specs(), "N1");
        assert!(script.contains("'diskutil' 'rename' 'disk2s2' 'it'\\''s \"mine\"'"));
        assert!(script.contains("@@DSKN1 end 1"));
        let a = applescript_for(&script);
        assert!(a.starts_with("do shell script \""));
        assert!(a.ends_with("\" with administrator privileges"));
        // No raw newline or unescaped quote survives inside the literal.
        let inner = &a["do shell script \"".len()..a.len() - "\" with administrator privileges".len()];
        assert!(!inner.contains('\n'));
        let mut prev = ' ';
        for ch in inner.chars() {
            if ch == '"' {
                assert_eq!(prev, '\\');
            }
            prev = if prev == '\\' && ch == '\\' { ' ' } else { ch };
        }
    }

    #[test]
    fn stdin_goes_through_printf() {
        let c = CommandSpec::new("diskutil", ["eraseDisk"]).with_stdin("a'b\n");
        let s = build_script(&[c], "N");
        assert!(s.contains("printf '%s' 'a'\\''b\n' | 'diskutil' 'eraseDisk'"));
    }

    fn output(nonce: &str, rc0: i32, second: bool) -> String {
        let mut o = format!(
            "@@DSK{nonce} exit 0 {rc0}\r@@DSK{nonce} stdout 0\rStarted\rDone\r@@DSK{nonce} stderr 0\r{}@@DSK{nonce} end 0\r",
            if rc0 == 0 { String::new() } else { "Could not unmount\r".to_string() }
        );
        if second {
            o.push_str(&format!(
                "@@DSK{nonce} exit 1 0\r@@DSK{nonce} stdout 1\r@@DSK{nonce} stderr 1\r@@DSK{nonce} end 1\r"
            ));
        }
        o
    }

    #[test]
    fn parses_success_and_stops_after_failure() {
        let r = parse_results(&specs(), "N2", &output("N2", 0, true));
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|x| x.output.success()));
        assert_eq!(r[0].output.stdout, "Started\nDone");
        assert_eq!(r[0].command, specs()[0]);

        let r = parse_results(&specs(), "N2", &output("N2", 1, false));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].output.status, Some(1));
        assert_eq!(r[0].output.stderr, "Could not unmount");
    }

    #[test]
    fn output_cannot_forge_a_marker_without_the_nonce() {
        // The command printed a fake marker for another nonce; it stays plain output.
        let out = "@@DSKN3 exit 0 0\n@@DSKN3 stdout 0\n@@DSKother end 0\n@@DSKN3 stderr 0\n@@DSKN3 end 0\n";
        let r = parse_results(&specs(), "N3", out);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].output.stdout, "@@DSKother end 0");
        // A cut-off script is a failure, never a success.
        let cut = "@@DSKN3 exit 0 0\n@@DSKN3 stdout 0\nhalf";
        let r = parse_results(&specs(), "N3", cut);
        assert_eq!(r.len(), 1);
        assert!(!r[0].output.success());
    }

    #[test]
    fn runs_one_osascript_call_for_the_whole_plan() {
        let runner = RecordingRunner::new();
        // The nonce is random, so answer from the recorded script: run once to learn it.
        let probe = OsascriptElevation.run_elevated(&specs(), &runner);
        assert!(probe.is_err(), "empty output is not success");
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "osascript");
        assert_eq!(calls[0].args[0], "-e");
        assert!(calls[0].args[1].contains("with administrator privileges"));
        assert!(calls[0].args[1].contains("diskutil"));
    }

    #[test]
    fn cancelled_prompt_is_an_elevation_error() {
        let runner = RecordingRunner::new();
        runner.push_output(CommandOutput::failed(
            1,
            "execution error: User canceled. (-128)",
        ));
        let e = OsascriptElevation.run_elevated(&specs(), &runner).unwrap_err();
        assert!(matches!(e, DiskError::Elevation(m) if m.contains("cancelled")));
    }
}
