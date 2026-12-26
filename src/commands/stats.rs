//! `!stats`: session listening stats for the server.
//!
//! Counted by the track-start observer as tracks begin playing (in-memory;
//! resets on restart). Not a music command: anyone in a server can view it.

use std::time::Duration;

use poise::CreateReply;
use poise::serenity_prelude::{CreateEmbed, CreateEmbedFooter};

use crate::commands::controls::{PANEL_COLOR, fmt_time};
use crate::modals::{Context, Error};

/// Top requesters shown on the stats embed.
const TOP_REQUESTERS: usize = 5;

#[poise::command(slash_command, prefix_command)]
pub async fn stats(ctx: Context<'_>) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        ctx.say("This command only works in a server.").await?;
        return Ok(());
    };

    let stats = ctx.data().stats.lock().await;
    let Some(guild_stats) = stats.get(&guild_id) else {
        ctx.say("Nothing has been played yet this session.").await?;
        return Ok(());
    };

    // Top requesters by tracks, then by listen time.
    let mut top: Vec<(&String, &crate::modals::UserStats)> = guild_stats.per_user.iter().collect();
    top.sort_by(|a, b| {
        b.1.tracks
            .cmp(&a.1.tracks)
            .then_with(|| b.1.seconds.cmp(&a.1.seconds))
    });
    top.truncate(TOP_REQUESTERS);

    let mut description = format!(
        "🎧 **{}** songs · **{}** listened",
        guild_stats.tracks_played,
        fmt_time(Duration::from_secs(guild_stats.listen_seconds))
    );
    if !top.is_empty() {
        description.push_str("\n\n**Top requesters:**");
        for (rank, (name, user_stats)) in top.iter().enumerate() {
            description.push_str(&format!(
                "\n{}. **{}** — {} songs · {}",
                rank + 1,
                name,
                user_stats.tracks,
                fmt_time(Duration::from_secs(user_stats.seconds))
            ));
        }
    }

    let title = match ctx.guild() {
        Some(guild) => format!("📊 Session stats — {}", guild.name),
        None => "📊 Session stats".to_owned(),
    };
    let embed = CreateEmbed::new()
        .title(title)
        .description(description)
        .color(PANEL_COLOR)
        .footer(CreateEmbedFooter::new("Session stats reset on restart"));

    ctx.send(CreateReply::default().embed(embed)).await?;
    Ok(())
}
