use crate::bot::Error;
use crate::bot::guild_config::GuildConfig;
use crate::state::AppState;
use keycloak::types::UserRepresentation;
use redis::AsyncCommands;
use serenity::all::{
    Cache, ChannelId, Colour, Context, CreateEmbed, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, GuildId, Http, Member, Mentionable,
    Permissions, RoleId, UserId,
};

/// Count members with a role from the gateway cache (fast; safe for large guilds).
pub fn count_guild_members_with_role_cached(
    guild_id: GuildId,
    cache: &Cache,
    role_id: RoleId,
) -> (usize, usize) {
    let Some(guild) = guild_id.to_guild_cached(cache) else {
        return (0, 0);
    };

    let total = usize::try_from(guild.member_count.get()).unwrap_or(usize::MAX);
    let verified = guild
        .members
        .iter()
        .filter(|m| m.roles.contains(&role_id))
        .count();

    (verified, total)
}

/// Normalize a Redis string value (migration may have left trailing newlines).
pub fn trim_redis_value(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Helper function to load the guild's configuration
pub async fn load_guild_config(
    http: &serenity::all::Http,
    redis: &mut redis::aio::ConnectionManager,
    guild_id: GuildId,
) -> Result<GuildConfig, Error> {
    GuildConfig::load(redis, http, guild_id).await
}

/// Check if a user has administrator permissions in a guild
pub async fn is_admin(
    ctx: &Context,
    member_option: &Option<Box<Member>>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<bool, Error> {
    // Get the member from the option or fetch it
    let member = match member_option {
        Some(m) => (**m).clone(),
        None => guild_id.member(&ctx.http, user_id).await?,
    };

    let guild = guild_id
        .to_guild_cached(&ctx.cache)
        .ok_or("Guild not found in cache")?;

    // Check if user is the owner
    if guild.owner_id == user_id {
        return Ok(true);
    }

    // For guild-wide permissions, compute from base roles
    let mut permissions = Permissions::empty();

    // Add @everyone role permissions
    if let Some(everyone_role) = guild.roles.get(&RoleId::new(guild_id.get())) {
        permissions |= everyone_role.permissions;
    }

    // Add member's role permissions
    for role_id in &member.roles {
        if let Some(role) = guild.roles.get(role_id) {
            permissions |= role.permissions;
        }
    }

    Ok(permissions.administrator())
}

/// Removes the member's verified, level and class roles
pub async fn remove_verification_roles(
    http: &Http,
    guild_config: &GuildConfig,
    member: &Member,
) -> Result<Vec<RoleId>, Error> {
    let mut removed_roles = Vec::new();

    if let Ok(verified_role) = guild_config.get_verified_role()
        && member.roles.contains(&verified_role)
    {
        member.remove_role(http, verified_role, None).await?;
        removed_roles.push(verified_role);
    }

    for role_id in member.roles.iter() {
        if guild_config.level_roles.values().any(|r| r == role_id)
            || guild_config.class_roles.values().any(|r| r == role_id)
        {
            if let Err(e) = member.remove_role(http, *role_id, None).await {
                tracing::warn!("Failed to remove role {}: {}", role_id, e);
            } else {
                removed_roles.push(*role_id);
            }
        }
    }

    Ok(removed_roles)
}

pub fn bans_key(guild_id: GuildId) -> String {
    format!("guild:{}:bans", guild_id)
}

pub fn ban_accounts_key(guild_id: GuildId, andrew_id: &str) -> String {
    format!("guild:{}:bans:{}", guild_id, andrew_id)
}

pub fn normalize_andrew_id(input: &str) -> Option<String> {
    let andrew_id = input.trim().to_ascii_lowercase();
    if andrew_id.is_empty() || !andrew_id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }

    Some(andrew_id)
}

pub async fn linked_discord_accounts(
    state: &AppState,
    keycloak_user_id: &str,
) -> Result<Vec<UserId>, Error> {
    let mut accounts = Vec::new();

    let linked = state.keycloak.get_discord_link(keycloak_user_id).await?;
    if let Some(id) = linked.and_then(|id| id.parse::<u64>().ok()) {
        accounts.push(UserId::new(id));
    }

    let mut conn = state.redis.clone();
    let redis_value = conn
        .get(format!("keycloak:{}:discord", keycloak_user_id))
        .await?;
    if let Some(id) = trim_redis_value(redis_value).and_then(|id| id.parse::<u64>().ok())
        && !accounts.contains(&UserId::new(id))
    {
        accounts.push(UserId::new(id));
    }

    Ok(accounts)
}

pub async fn send_log_embed(http: &Http, channel_id: ChannelId, embed: CreateEmbed<'_>) {
    if let Err(e) = http
        .send_message(
            channel_id.into(),
            Vec::new(),
            &CreateMessage::new().embed(embed),
        )
        .await
    {
        tracing::warn!("Failed to send log to channel {}: {}", channel_id, e);
    }
}

pub fn ephemeral(content: String) -> CreateInteractionResponse<'static> {
    CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .content(content)
            .ephemeral(true),
    )
}

pub fn format_users(users: &[UserId]) -> String {
    if users.is_empty() {
        return "None".to_string();
    }

    users
        .iter()
        .map(|id| id.mention().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn keycloak_user_embed(user: UserRepresentation) -> CreateEmbed<'static> {
    let username = user.username.unwrap_or_else(|| "Unknown".to_string());
    let email = user.email.unwrap_or_else(|| "Not provided".to_string());

    let first_name = user.first_name.unwrap_or_default();
    let last_name = user.last_name.unwrap_or_default();
    let full_name = if !first_name.is_empty() || !last_name.is_empty() {
        format!("{} {}", first_name, last_name).trim().to_string()
    } else {
        "Not provided".to_string()
    };

    CreateEmbed::new()
        .field("Andrew ID", username, false)
        .field("Full Name", full_name, false)
        .field("Email", email, false)
        .colour(Colour::BLUE)
}
