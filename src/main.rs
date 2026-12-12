use std::env::var;

mod bot;
mod commands;
mod modals;

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    dotenv::dotenv().ok();
    let token = var("DISCORD_TOKEN").expect("No Discord Token present");
    let mut poise_bot = bot::create_bot(&token).await;
    poise_bot.start().await.unwrap();
}
