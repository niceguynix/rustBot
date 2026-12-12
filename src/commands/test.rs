use crate::modals::{Context, Error};
use poise::command;

#[command(prefix_command, slash_command)]
pub async fn ping(ctx: Context<'_>) -> Result<(), Error> {
    let _ = ctx.say("pong bruh").await;
    Ok(())
}
