//! `makakoo` — umbrella CLI for Makakoo OS.
//!
//! This binary is the unified entry point the user's shell and every
//! infected CLI host invokes. It covers the read paths that power
//! everyday workflow (search, query, promotions) and the write paths
//! that touch persistent state (nursery hatch, sancho tick, dream,
//! skill runner). The MCP server is exposed as a subcommand that
//! re-execs the `makakoo-mcp` binary side-by-side in the same release
//! dir so distribution stays a single bundle.
//!
//! T16 wave 5 scope. Daemon + infect subcommands land in T17.
//!
//! The crate-level `#[allow(dead_code)]` is intentional: wave 5 lands
//! a wider public API surface than the subcommands actually consume
//! (e.g. `ctx.chat()`, `ctx.graph()`, secrets key constants) so later
//! waves can wire new subcommands without reshaping core types.

#![allow(dead_code)]

use clap::Parser;

mod cli;
mod commands;
mod context;
mod daemon;
mod detect;
mod infect;
mod okf;
mod output;
mod secrets;
mod skill_runner;
#[cfg(test)]
mod test_support;

use cli::Cli;

fn main() -> anyhow::Result<()> {
    // Logs to stderr — stdout is reserved for human-readable command
    // output (tables, JSON). Format + default level controlled by the
    // shared makakoo-core helper; $MAKAKOO_LOG_FORMAT selects compact|
    // pretty|json output.
    makakoo_core::telemetry::init_stderr("warn");

    // Search is the hot path. Use the same clap arguments as the full
    // command tree without constructing hundreds of unrelated subcommands.
    let command = if std::env::args_os().nth(1).is_some_and(|s| s == "search") {
        let args = std::iter::once(std::ffi::OsString::from("makakoo search"))
            .chain(std::env::args_os().skip(2));
        Some(cli::Commands::Search(cli::SearchArgs::parse_from(args)))
    } else {
        Cli::parse().command
    };
    let ctx = context::CliContext::new()?;
    let Some(command) = command else {
        // Bare `makakoo` (no subcommand) — print a friendly first-run
        // banner instead of clap's "subcommand required" error. Adapts
        // its next-step suggestions based on whether `~/.makakoo/` is
        // already populated. Tytus v0.6 Phase A pattern.
        commands::default_banner::run(&ctx);
        std::process::exit(0);
    };
    // Plain FTS is synchronous SQLite work. Skip Tokio entirely on this path.
    if let cli::Commands::Search(args) = &command {
        if !args.semantic {
            finish(commands::search::keyword(&ctx, &args.query, args.limit));
        }
    }
    run(command, ctx)
}

#[tokio::main(flavor = "multi_thread")]
async fn run(command: cli::Commands, ctx: context::CliContext) -> anyhow::Result<()> {
    finish(commands::dispatch(command, &ctx).await)
}

fn finish(result: anyhow::Result<i32>) -> ! {
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            output::print_error(format!("{e:#}"));
            std::process::exit(1);
        }
    }
}
