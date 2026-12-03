pub mod ban;
pub mod config;
pub mod lookup;
pub mod reverify;
pub mod unban;
mod utils;
pub mod verify;

use crate::bot::Error;
use serenity::all::{Command, Context};

/// Register all slash commands globally
pub async fn register_commands(ctx: &Context) -> Result<(), Error> {
    let commands = [
        verify::register(),
        lookup::register(),
        config::register(),
        reverify::register(),
        ban::register(),
        unban::register(),
    ];

    Command::set_global_commands(&ctx.http, &commands).await?;

    Ok(())
}
