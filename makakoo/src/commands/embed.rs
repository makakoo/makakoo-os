//! Manage the on-device embedding bundle without opening the Brain.

use makakoo_core::embeddings::install;
use serde_json::json;

use crate::{cli::EmbedCmd, context::CliContext};

pub async fn run(ctx: &CliContext, cmd: EmbedCmd) -> anyhow::Result<i32> {
    let home = ctx.home();
    match cmd {
        EmbedCmd::Install { json } => {
            let result = install::install(home, |progress| {
                if json {
                    println!("{}", json!(progress));
                } else {
                    println!(
                        "{}: {} ({} bytes)",
                        progress.event, progress.file, progress.bytes
                    );
                }
            })
            .await;
            if let Err(error) = result {
                if json {
                    println!("{}", json!({"event": "error", "error": error.to_string()}));
                    return Ok(1);
                }
                return Err(error.into());
            }
        }
        EmbedCmd::Status { json } => {
            let status = install::status(home);
            if json {
                println!("{}", json!(status));
            } else {
                println!(
                    "{}: {}, {} dimensions, {} bytes",
                    status.model,
                    if status.installed {
                        "installed"
                    } else {
                        "not installed"
                    },
                    status.dim,
                    status.bytes
                );
            }
        }
        EmbedCmd::Remove => {
            install::remove(home)?;
            println!("{} is no longer installed.", install::MODEL);
        }
    }
    Ok(0)
}
