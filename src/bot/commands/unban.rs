use crate::bot::Error;
use crate::state::AppState;
use redis::AsyncCommands;
use serenity::all::{
    CommandInteraction, CommandOptionType, Context, CreateCommand, CreateCommandOption,
    CreateEmbed, Mentionable, Permissions, ResolvedValue, Timestamp, UserId,
};
use std::sync::Arc;

use super::utils::{
    ban_accounts_key, bans_key, ephemeral, format_users, is_admin, load_guild_config,
    normalize_andrew_id, send_log_embed,
};

/// Register the unban command
pub fn register() -> CreateCommand<'static> {
    CreateCommand::new("unban")
        .description("Lift an Andrew ID ban and its Discord bans in this server")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "andrewid", "Andrew ID to unban")
                .required(true)
                .max_length(32),
        )
        .default_member_permissions(Permissions::ADMINISTRATOR)
}

/// Handle the unban command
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
        let response = ephemeral("You need administrator permissions to unban users.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    }

    let andrew_id =
        command
            .data
            .options()
            .into_iter()
            .find_map(|option| match (option.name, option.value) {
                ("andrewid", ResolvedValue::String(s)) => normalize_andrew_id(s),
                _ => None,
            });

    let Some(andrew_id) = andrew_id else {
        let response = ephemeral("Please provide a valid Andrew ID.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    };

    let mut conn = state.redis.clone();
    let bans_key = bans_key(guild_id);
    if !conn.hexists::<_, _, bool>(&bans_key, &andrew_id).await? {
        let response = ephemeral(format!("Andrew ID `{}` is not banned.", andrew_id));
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    }

    let accounts_key = ban_accounts_key(guild_id, &andrew_id);
    let accounts: Vec<u64> = conn.smembers(&accounts_key).await?;
    let audit_reason = format!("Andrew ID {} unbanned by {}", andrew_id, command.user.name);
    let mut unbanned = Vec::new();
    let mut failed = Vec::new();
    for user_id in accounts.into_iter().map(UserId::new) {
        if let Err(e) = guild_id
            .unban(&ctx.http, user_id, Some(&audit_reason))
            .await
        {
            tracing::warn!("Failed to unban {} in guild {}: {}", user_id, guild_id, e);
        }

        // Already lifted by hand counts as lifted
        if ctx.http.get_ban(guild_id, user_id).await?.is_some() {
            failed.push(user_id);
            continue;
        }

        let _: () = conn.srem(&accounts_key, user_id.get()).await?;
        unbanned.push(user_id);
    }

    if !failed.is_empty() {
        let response = ephemeral(format!(
            "Failed to unban {}, so Andrew ID `{}` stays banned. Check that the bot has Ban Members.",
            format_users(&failed),
            andrew_id
        ));
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    }

    let _: () = conn.hdel(&bans_key, &andrew_id).await?;

    if let Ok(guild_config) = load_guild_config(&ctx.http, &mut conn, guild_id).await
        && let Some(channel_id) = guild_config.get_log_channel()
    {
        let embed = CreateEmbed::new()
            .title("Andrew ID Unbanned")
            .color(0xA6E3A1) // Green
            .field("Andrew ID", andrew_id.clone(), false)
            .field("Accounts Unbanned", format_users(&unbanned), false)
            .field("Unbanned By", command.user.mention().to_string(), false)
            .timestamp(Timestamp::now());

        send_log_embed(&ctx.http, channel_id, embed).await;
    }

    let mut message = format!("Unbanned Andrew ID `{}` in this server.", andrew_id);
    if !unbanned.is_empty() {
        message.push_str(&format!("\nUnbanned {}.", format_users(&unbanned)));
    }

    command
        .create_response(&ctx.http, ephemeral(message))
        .await?;

    Ok(())
}
