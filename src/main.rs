use std::env::var;

mod bot;
mod commands;
mod modals;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv::dotenv().ok()?;
    let token = var("DISCORD_TOKEN")?;
    let client = bot::create_bot(&token).await?;
    client.start().await?;
    eprintln!("fambot is ready on server — listening for commands");
    Ok(())
}
