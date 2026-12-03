//! `dirscape` / `ds`: the command line.
//!
//! Every command talks to a [`dirscape_proto::Client`]: the background service when it answers,
//! otherwise an engine inside this process (`conn`). File actions (trash, relocate, compress,
//! duplicate hashing) always run here, in the user's own process, and are logged.

mod bench;
mod bench_agent;
mod cli;
mod cmd;
mod diskfmt;
mod conn;
mod err;
mod fmt;
mod mcp;
mod out;
mod procstat;
mod render;
mod schema;
mod when;

use clap::Parser;

fn main() {
    let code = real_main();
    // Sessions are dropped (and in-process indexes saved) before this point.
    std::process::exit(code);
}

fn real_main() -> i32 {
    let cli = cli::Cli::parse();
    let json = cli.global.json;
    match cmd::run(cli) {
        Ok(()) => 0,
        Err(e) => {
            e.report(json);
            e.exit_code()
        }
    }
}
