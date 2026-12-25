use std::env::var;

mod bot;
mod commands;
mod modals;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenv::dotenv().ok();
    let token = var("DISCORD_TOKEN").expect("No Discord Token present");
    let mut client = bot::create_bot(&token).await?;
    client.start().await?;
    eprintln!("fambot is ready — listening for commands");
    Ok(())
}
