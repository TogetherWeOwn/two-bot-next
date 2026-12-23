//! How many Discord servers one small box can run. See README.md.
//!
//! `rig migrate` prepares the database, `rig fleet` starts one real bot process per simulated
//! server inside the box, and `rig load` plays Discord for all of them and writes the result.

mod discord;
mod fleet;
mod load;
mod world;

use anyhow::{bail, Context, Result};
use std::collections::HashMap;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let mut flags = HashMap::new();
    while let Some(flag) = args.next() {
        let name = flag
            .strip_prefix("--")
            .context("flags start with --")?
            .to_owned();
        flags.insert(name, args.next().context("every flag takes a value")?);
    }
    let text = |name: &str| {
        flags
            .get(name)
            .cloned()
            .with_context(|| format!("--{name} is missing"))
    };
    let number = |name: &str| -> Result<u64> { Ok(text(name)?.parse()?) };
    let runtime = tokio::runtime::Runtime::new()?;
    match command.as_str() {
        "migrate" => runtime.block_on(async {
            two_bot_cutover::connect(world::DATABASE_URL, 2, false)
                .await?
                .close()
                .await;
            two_bot_store::Store::connect(world::DATABASE_URL, false).await?;
            Ok(())
        }),
        "fleet" => runtime.block_on(fleet::run(
            number("servers")?,
            &text("bot")?,
            &text("logs")?,
            &text("database")?,
        )),
        "load" => runtime.block_on(load::run(load::Plan {
            servers: number("servers")?,
            fill: number("fill")?,
            settle: number("settle")?,
            measure: number("measure")?,
            out: text("out")?,
        })),
        _ => bail!("usage: rig migrate | fleet | load"),
    }
}
