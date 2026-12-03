//! Running OS tools, and the elevation hook.
//!
//! Backends never spawn processes themselves for disk changes. They describe each step as a
//! [`CommandSpec`] (program, arguments, optional stdin such as a diskpart script); the safety
//! engine shows those exact specs in the plan and later hands the same specs to the
//! [`Elevation`] hook, which runs them through a [`CommandRunner`].
//!
//! - [`SystemRunner`] spawns real processes (no shell, arguments passed as-is).
//! - [`RecordingRunner`] records every spec and returns scripted outputs; use it in tests and in
//!   backend unit tests.
//! - [`Elevation`] implementations: [`AlreadyElevated`] (the caller is the short-lived elevated
//!   helper itself, or a test), [`PrefixElevation`] (`sudo -n --` / `pkexec`). Windows UAC and
//!   the macOS authorization dialog need a helper process; their backends implement
//!   [`Elevation`] for it.

use std::collections::VecDeque;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{DiskError, Result};

/// One OS tool invocation, exactly as it will run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Fed to the program's stdin (diskpart scripts, `sfdisk` input).
    pub stdin: Option<String>,
}

impl CommandSpec {
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            stdin: None,
        }
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    /// One line, arguments quoted when they contain spaces or quotes. For display only; the
    /// runner never goes through a shell.
    pub fn render(&self) -> String {
        let mut out = quote(&self.program);
        for a in &self.args {
            out.push(' ');
            out.push_str(&quote(a));
        }
        if self.stdin.is_some() {
            out.push_str("  < (script below)");
        }
        out
    }
}

fn quote(s: &str) -> String {
    if !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '$' | ';' | '&' | '|'))
    {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// What a command produced.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommandOutput {
    /// Exit code; `None` when killed by a signal.
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }
    pub fn failed(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            status: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

/// Runs one command. Implementations must not use a shell.
pub trait CommandRunner: Send + Sync {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput>;
}

/// Spawns real processes.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = c.spawn()?;
        if let Some(input) = &cmd.stdin
            && let Some(mut s) = child.stdin.take()
        {
            s.write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        Ok(CommandOutput {
            status: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Records every command and returns scripted outputs (success with empty output when the script
/// runs out). Never spawns anything.
#[derive(Debug, Default)]
pub struct RecordingRunner {
    calls: Mutex<Vec<CommandSpec>>,
    script: Mutex<VecDeque<CommandOutput>>,
}

impl RecordingRunner {
    pub fn new() -> Self {
        Self::default()
    }
    /// Queue the output for the next call.
    pub fn push_output(&self, out: CommandOutput) {
        self.script.lock().unwrap().push_back(out);
    }
    pub fn calls(&self) -> Vec<CommandSpec> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        self.calls.lock().unwrap().push(cmd.clone());
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| CommandOutput::ok("")))
    }
}

/// Result of one command inside an execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: CommandSpec,
    pub output: CommandOutput,
}

/// Gets elevated rights for exactly one plan's commands, then gives them up.
///
/// Implementations run `commands` in order and stop at the first one that fails, returning the
/// results so far (the failed one last). Returning `Err` means elevation itself failed (user
/// cancelled UAC, wrong password) and nothing ran.
pub trait Elevation: Send + Sync {
    fn run_elevated(
        &self,
        commands: &[CommandSpec],
        runner: &dyn CommandRunner,
    ) -> Result<Vec<CommandResult>>;
}

fn run_in_order(
    commands: impl Iterator<Item = (CommandSpec, CommandSpec)>,
    runner: &dyn CommandRunner,
) -> Result<Vec<CommandResult>> {
    let mut results = Vec::new();
    for (shown, actual) in commands {
        let output = runner.run(&actual)?;
        let ok = output.success();
        results.push(CommandResult {
            command: shown,
            output,
        });
        if !ok {
            break;
        }
    }
    Ok(results)
}

/// The process already has the rights it needs (it is the elevated helper, or a test).
#[derive(Debug, Default, Clone, Copy)]
pub struct AlreadyElevated;

impl Elevation for AlreadyElevated {
    fn run_elevated(
        &self,
        commands: &[CommandSpec],
        runner: &dyn CommandRunner,
    ) -> Result<Vec<CommandResult>> {
        run_in_order(commands.iter().map(|c| (c.clone(), c.clone())), runner)
    }
}

/// Prefixes each command with an elevation program, for example `sudo -n --` or `pkexec`.
/// The log records the command as shown in the plan, not the prefixed form.
#[derive(Debug, Clone)]
pub struct PrefixElevation {
    pub program: String,
    pub args: Vec<String>,
}

impl PrefixElevation {
    /// `sudo -n --` (fails instead of prompting when no cached credential exists).
    pub fn sudo_non_interactive() -> Self {
        Self {
            program: "sudo".into(),
            args: vec!["-n".into(), "--".into()],
        }
    }
    /// `pkexec` (polkit dialog on desktops).
    pub fn pkexec() -> Self {
        Self {
            program: "pkexec".into(),
            args: vec![],
        }
    }
}

impl Elevation for PrefixElevation {
    fn run_elevated(
        &self,
        commands: &[CommandSpec],
        runner: &dyn CommandRunner,
    ) -> Result<Vec<CommandResult>> {
        if self.program.is_empty() {
            return Err(DiskError::Elevation("empty elevation program".into()));
        }
        run_in_order(
            commands.iter().map(|c| {
                let mut args = self.args.clone();
                args.push(c.program.clone());
                args.extend(c.args.iter().cloned());
                let actual = CommandSpec {
                    program: self.program.clone(),
                    args,
                    stdin: c.stdin.clone(),
                };
                (c.clone(), actual)
            }),
            runner,
        )
    }
}
