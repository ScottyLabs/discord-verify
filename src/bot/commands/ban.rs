use crate::bot::Error;
use crate::state::AppState;
use redis::AsyncCommands;
use serenity::all::{
    ChannelId, CommandInteraction, CommandOptionType, Context, CreateCommand, CreateCommandOption,
    CreateEmbed, GuildId, Http, Mentionable, Permissions, ResolvedValue, Timestamp, UserId,
};
use std::sync::Arc;

use super::utils::{
    ban_accounts_key, bans_key, ephemeral, format_users, is_admin, linked_discord_accounts,
    load_guild_config, normalize_andrew_id, send_log_embed,
};

/// Register the ban command
pub fn register() -> CreateCommand<'static> {
    CreateCommand::new("ban")
        .description("Ban an Andrew ID and its linked Discord accounts from this server")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "andrewid", "Andrew ID to ban")
                .required(true)
                .max_length(32),
        )
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "reason", "Reason for the ban")
                .required(false)
                .max_length(400),
        )
        .default_member_permissions(Permissions::ADMINISTRATOR)
}

/// Handle the ban command
pub async fn handle(
    ctx: &Context,
    command: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), Error> {
    let Some(guild_id) = command.guild_id else {
        let response = ephemeral("This command can only be used in a server.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    };

    if !is_admin(ctx, &command.member, guild_id, command.user.id).await? {
        let response = ephemeral("You need administrator permissions to ban users.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    }

    let mut andrew_id = None;
    let mut reason = None;
    for option in command.data.options() {
        match (option.name, option.value) {
            ("andrewid", ResolvedValue::String(s)) => andrew_id = normalize_andrew_id(s),
            ("reason", ResolvedValue::String(s)) => reason = Some(s),
            _ => {}
        }
    }

    let Some(andrew_id) = andrew_id else {
        let response = ephemeral("Please provide a valid Andrew ID.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    };

    let accounts = match state.keycloak.find_user_by_andrewid(&andrew_id).await? {
        Some(user) => match user.id {
            Some(id) => linked_discord_accounts(state, &id).await?,
            None => Vec::new(),
        },
        None => Vec::new(),
    };

    let mut conn = state.redis.clone();
    let _: () = conn
        .hset(bans_key(guild_id), &andrew_id, reason.unwrap_or(""))
        .await?;

    let audit_reason = format!(
        "Andrew ID {} banned by {}: {}",
        andrew_id,
        command.user.name,
        reason.unwrap_or("No reason given")
    );
    let mut banned = Vec::new();
    let mut already_banned = Vec::new();
    let mut failed = Vec::new();
    for user_id in accounts {
        match ban_account(
            &ctx.http,
            state,
            guild_id,
            user_id,
            &andrew_id,
            &audit_reason,
        )
        .await
        {
            Ok(true) => banned.push(user_id),
            Ok(false) => already_banned.push(user_id),
            Err(e) => {
                tracing::warn!("Failed to ban {} in guild {}: {}", user_id, guild_id, e);
                failed.push(user_id);
            }
        }
    }

    if let Ok(guild_config) = load_guild_config(&ctx.http, &mut conn, guild_id).await
        && let Some(channel_id) = guild_config.get_log_channel()
    {
        let mut embed = CreateEmbed::new()
            .title("Andrew ID Banned")
            .color(0xF38BA8) // Red
            .field("Andrew ID", andrew_id.clone(), false)
            .field("Accounts Banned", format_users(&banned), false)
            .field("Banned By", command.user.mention().to_string(), false)
            .field("Reason", reason.unwrap_or("None"), false)
            .timestamp(Timestamp::now());
        if !failed.is_empty() {
            embed = embed.field("Failed to Ban", format_users(&failed), false);
        }

        send_log_embed(&ctx.http, channel_id, embed).await;
    }

    let mut message = format!("Banned Andrew ID `{}` in this server.", andrew_id);
    if banned.is_empty() && already_banned.is_empty() && failed.is_empty() {
        message.push_str(
            "\nNo Discord account is linked to it. Any account that verifies with it here will be banned.",
        );
    }
    if !banned.is_empty() {
        message.push_str(&format!("\nBanned {}.", format_users(&banned)));
    }
    if !already_banned.is_empty() {
        message.push_str(&format!(
            "\n{} was already banned, so `/unban` will leave that ban in place.",
            format_users(&already_banned)
        ));
    }
    if !failed.is_empty() {
        message.push_str(&format!(
            "\nFailed to ban {}. Check that the bot has Ban Members and its role is above theirs.",
            format_users(&failed)
        ));
    }

    command
        .create_response(&ctx.http, ephemeral(message))
        .await?;

    Ok(())
}

/// Bans and records an account for `/unban`, or returns false if it was already banned
async fn ban_account(
    http: &Http,
    state: &AppState,
    guild_id: GuildId,
    user_id: UserId,
    andrew_id: &str,
    reason: &str,
) -> Result<bool, Error> {
    if http.get_ban(guild_id, user_id).await?.is_some() {
        return Ok(false);
    }

    let mut conn = state.redis.clone();
    let key = ban_accounts_key(guild_id, andrew_id);
    let _: () = conn.sadd(&key, user_id.get()).await?;

    if let Err(e) = guild_id.ban(http, user_id, 0, Some(reason)).await {
        let _: () = conn.srem(&key, user_id.get()).await?;
        return Err(e.into());
    }

    Ok(true)
}

/// Ban an account that verified with a banned Andrew ID, logging the ban if it succeeds
pub async fn ban_verifying_account(
    http: &Http,
    state: &AppState,
    guild_id: GuildId,
    user_id: UserId,
    andrew_id: &str,
    log_channel: Option<ChannelId>,
) {
    let reason = format!("Verified with banned Andrew ID {}", andrew_id);
    if let Err(e) = ban_account(http, state, guild_id, user_id, andrew_id, &reason).await {
        tracing::warn!("Failed to ban {} in guild {}: {}", user_id, guild_id, e);
        return;
    }

    if let Some(channel_id) = log_channel {
        let embed = CreateEmbed::new()
            .title("Banned Andrew ID Verified")
            .color(0xF38BA8) // Red
            .field("User", user_id.mention().to_string(), false)
            .field("Andrew ID", andrew_id.to_string(), false)
            .timestamp(Timestamp::now());
        send_log_embed(http, channel_id, embed).await;
    }
}
