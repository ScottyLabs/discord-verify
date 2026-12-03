use crate::bot::Error;
use crate::state::AppState;
use keycloak::types::UserRepresentation;
use redis::AsyncCommands;
use serenity::all::{
    CommandInteraction, CommandOptionType, Context, CreateCommand, CreateCommandOption,
    CreateInteractionResponse, CreateInteractionResponseMessage, Mentionable, Permissions,
    ResolvedValue, UserId,
};
use std::sync::Arc;

use super::utils::{ephemeral, keycloak_user_embed, normalize_andrew_id, trim_redis_value};

/// Register the lookup command
pub fn register() -> CreateCommand<'static> {
    CreateCommand::new("lookup")
        .description("Display user information for a verified Discord user or Andrew ID")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::User,
                "user",
                "User to get info for (defaults to you)",
            )
            .required(false),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                "andrewid",
                "Andrew ID to find the Discord account for",
            )
            .required(false)
            .max_length(32),
        )
        .default_member_permissions(Permissions::ADMINISTRATOR)
}

/// Handle the lookup command
pub async fn handle(
    ctx: &Context,
    command: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), Error> {
    let user = &command.user;

    // This command can only be used in a server
    if command.guild_id.is_none() {
        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content("This command can only be used in a server.")
                .ephemeral(true),
        );
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    }

    let mut target_user = None;
    let mut andrew_id = None;
    for option in command.data.options() {
        match option.value {
            ResolvedValue::User(u, _) => target_user = Some(u),
            ResolvedValue::String(s) => andrew_id = Some(s),
            _ => {}
        }
    }

    let target_user = match (target_user, andrew_id) {
        (Some(_), Some(_)) => {
            let response =
                ephemeral("Provide either a user or an Andrew ID, not both.".to_string());
            command.create_response(&ctx.http, response).await?;
            return Ok(());
        }
        (None, Some(input)) => return handle_andrew_id(ctx, command, state, input).await,
        (Some(u), None) => u,
        (None, None) => user,
    };

    // Look up Keycloak user ID from Redis
    let mut conn = state.redis.clone();
    let redis_key = format!("discord:{}:keycloak", target_user.id);

    let keycloak_user_id = match trim_redis_value(conn.get(&redis_key).await?) {
        Some(id) => id,
        None => {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!("{} is not verified.", target_user.mention()))
                    .ephemeral(true),
            );
            command.create_response(&ctx.http, response).await?;
            return Ok(());
        }
    };

    // Fetch user info from Keycloak
    let keycloak_user = match state.keycloak.get_user(&keycloak_user_id).await {
        Ok(user) => user,
        Err(e) => {
            tracing::error!("Failed to fetch Keycloak user info: {}", e);
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("Failed to fetch user information from Keycloak.")
                    .ephemeral(true),
            );
            command.create_response(&ctx.http, response).await?;
            return Ok(());
        }
    };

    let embed = keycloak_user_embed(keycloak_user)
        .title(format!("User Information for {}", target_user.name));

    let response = CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .embed(embed)
            .ephemeral(true),
    );
    command.create_response(&ctx.http, response).await?;

    Ok(())
}

async fn handle_andrew_id(
    ctx: &Context,
    command: &CommandInteraction,
    state: &AppState,
    input: &str,
) -> Result<(), Error> {
    let Some(andrew_id) = normalize_andrew_id(input) else {
        let response = ephemeral("Please provide a valid Andrew ID.".to_string());
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    };

    let Some((keycloak_user, discord_id)) = find_discord_account(state, &andrew_id).await? else {
        let response = ephemeral(format!(
            "No Discord account is verified as `{}`.",
            andrew_id
        ));
        command.create_response(&ctx.http, response).await?;
        return Ok(());
    };

    let embed = keycloak_user_embed(keycloak_user)
        .title(format!("User Information for {}", andrew_id))
        .field("Discord Account", discord_id.mention().to_string(), false);

    let response = CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .embed(embed)
            .ephemeral(true),
    );
    command.create_response(&ctx.http, response).await?;

    Ok(())
}

/// Resolve an Andrew ID to the Discord account verified with it
async fn find_discord_account(
    state: &AppState,
    andrew_id: &str,
) -> Result<Option<(UserRepresentation, UserId)>, Error> {
    let Some(keycloak_user) = state.keycloak.find_user_by_andrewid(andrew_id).await? else {
        return Ok(None);
    };
    let Some(keycloak_user_id) = keycloak_user.id.as_deref() else {
        return Ok(None);
    };

    let mut conn = state.redis.clone();
    let discord_id = trim_redis_value(
        conn.get(format!("keycloak:{}:discord", keycloak_user_id))
            .await?,
    )
    .and_then(|id| id.parse::<u64>().ok());
    let Some(discord_id) = discord_id else {
        return Ok(None);
    };

    Ok(Some((keycloak_user, UserId::new(discord_id))))
}
