use crate::bot::Error;
use crate::bot::guild_config::RoleMode;
use crate::state::{AppState, RoleModeSession};
use redis::AsyncCommands;
use serenity::all::{
    ButtonStyle, Channel, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
    ComponentInteractionDataKind, Context, CreateActionRow, CreateButton, CreateCommand,
    CreateComponent, CreateContainer, CreateContainerComponent, CreateInteractionResponse,
    CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, CreateSeparator,
    CreateTextDisplay, EditInteractionResponse, GuildId, Mentionable, MessageFlags, Permissions,
    RoleId, UserId,
};
use std::sync::Arc;

use super::utils::{count_guild_members_with_role_cached, ephemeral, is_admin, load_guild_config};

const VERIFIED_ROLE: &str = "config:verified_role";
const UNVERIFIED_ROLE: &str = "config:unverified_role";
const LOG_CHANNEL: &str = "config:log_channel";
const ROLE_MODE: &str = "config:role_mode";
const CUSTOM_ROLES: &str = "config:custom_roles";
const SAVE_ROLES: &str = "config:save_roles";
const BACK: &str = "config:back";

const NOT_ADMIN: &str = "You need administrator permissions to configure this server.";

/// Generate ASCII progress bar
fn generate_progress_bar(current: usize, total: usize, width: usize) -> String {
    if total == 0 {
        return format!("[{}] 0%", " ".repeat(width));
    }

    let current = current.min(total);
    let percentage = (current * 100 + total / 2) / total;
    let filled = (current * width + total / 2) / total;
    let empty = width.saturating_sub(filled);

    format!(
        "[{}{}] {}%",
        "█".repeat(filled),
        "░".repeat(empty),
        percentage
    )
}

/// Register the config command
pub fn register() -> CreateCommand<'static> {
    CreateCommand::new("config")
        .description("View and change this server's verification settings")
        .default_member_permissions(Permissions::ADMINISTRATOR)
}

/// Handle the config command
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
        command
            .create_response(&ctx.http, ephemeral(NOT_ADMIN.to_string()))
            .await?;
        return Ok(());
    }

    command.defer_ephemeral(&ctx.http).await?;

    let panel = render_panel(ctx, state, guild_id, None).await?;
    command.edit_response(&ctx.http, panel).await?;

    Ok(())
}

/// Handle changes made in the config panel
pub async fn handle_component(
    ctx: &Context,
    interaction: &ComponentInteraction,
    state: &Arc<AppState>,
) -> Result<(), Error> {
    let custom_id = interaction.data.custom_id.as_str();
    let Some(guild_id) = interaction.guild_id else {
        return Ok(());
    };

    if !is_admin(ctx, &interaction.member, guild_id, interaction.user.id).await? {
        interaction
            .create_response(&ctx.http, ephemeral(NOT_ADMIN.to_string()))
            .await?;
        return Ok(());
    }

    let session_key = (guild_id, interaction.user.id);

    // Picking custom roles only updates the session until Save is pressed
    if custom_id == CUSTOM_ROLES {
        if let ComponentInteractionDataKind::StringSelect { values } = &interaction.data.kind
            && let Some(session) = state.role_mode_sessions.write().await.get_mut(&session_key)
        {
            session.set_custom_roles(values.to_vec());
        }

        interaction
            .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
            .await?;
        return Ok(());
    }

    interaction
        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
        .await?;

    let notice = match (custom_id, &interaction.data.kind) {
        (VERIFIED_ROLE, ComponentInteractionDataKind::RoleSelect { values }) => Some(
            set_role(
                ctx,
                state,
                guild_id,
                RoleSetting::Verified,
                values.first().copied(),
            )
            .await?,
        ),
        (UNVERIFIED_ROLE, ComponentInteractionDataKind::RoleSelect { values }) => Some(
            set_role(
                ctx,
                state,
                guild_id,
                RoleSetting::Unverified,
                values.first().copied(),
            )
            .await?,
        ),
        (LOG_CHANNEL, ComponentInteractionDataKind::ChannelSelect { values }) => {
            Some(set_log_channel(ctx, state, guild_id, values.first().copied()).await?)
        }
        (ROLE_MODE, ComponentInteractionDataKind::StringSelect { values }) => {
            let mode = values.first().map(String::as_str).unwrap_or("none");
            if mode != "none" {
                state
                    .role_mode_sessions
                    .write()
                    .await
                    .insert(session_key, RoleModeSession::new(mode.to_string()));
                interaction
                    .edit_response(&ctx.http, role_mode_view(mode))
                    .await?;
                return Ok(());
            }

            let mut conn = state.redis.clone();
            let _: () = conn
                .set(format!("guild:{}:role_mode", guild_id), "none")
                .await?;
            Some("Role mode set to None. Only the verified role is assigned.".to_string())
        }
        (SAVE_ROLES, _) => Some(save_roles(ctx, state, guild_id, interaction.user.id).await),
        (BACK, _) => {
            state.role_mode_sessions.write().await.remove(&session_key);
            None
        }
        _ => None,
    };

    let panel = render_panel(ctx, state, guild_id, notice).await?;
    interaction.edit_response(&ctx.http, panel).await?;

    Ok(())
}

#[derive(Clone, Copy)]
enum RoleSetting {
    Verified,
    Unverified,
}

impl RoleSetting {
    fn key(self, guild_id: GuildId) -> String {
        match self {
            Self::Verified => format!("guild:{}:role:verified", guild_id),
            Self::Unverified => format!("guild:{}:role:unverified", guild_id),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Verified => "Verified role",
            Self::Unverified => "Unverified role",
        }
    }
}

/// Saves or clears a role setting
async fn set_role(
    ctx: &Context,
    state: &AppState,
    guild_id: GuildId,
    setting: RoleSetting,
    role_id: Option<RoleId>,
) -> Result<String, Error> {
    let mut conn = state.redis.clone();

    let Some(role_id) = role_id else {
        let _: () = conn.del(setting.key(guild_id)).await?;
        return Ok(format!("{} removed.", setting.label()));
    };

    if let Some(problem) = unassignable_reason(ctx, guild_id, role_id).await? {
        return Ok(problem);
    }

    let _: () = conn.set(setting.key(guild_id), role_id.get()).await?;

    Ok(format!("{} set to {}.", setting.label(), role_id.mention()))
}

/// Checks that the bot can assign the role
async fn unassignable_reason(
    ctx: &Context,
    guild_id: GuildId,
    role_id: RoleId,
) -> Result<Option<String>, Error> {
    if role_id.get() == guild_id.get() {
        return Ok(Some("@everyone can't be used here.".to_string()));
    }

    let roles = guild_id.roles(&ctx.http).await?;
    let Some(role) = roles.get(&role_id) else {
        return Ok(Some("That role no longer exists.".to_string()));
    };
    if role.managed() {
        return Ok(Some(format!(
            "{} is managed by an integration, so I can't assign it.",
            role.mention()
        )));
    }

    let bot_user_id = ctx.cache.current_user().id;
    let bot_member = guild_id.member(&ctx.http, bot_user_id).await?;
    let bot_position = bot_member
        .roles
        .iter()
        .filter_map(|id| roles.get(id))
        .map(|r| r.position)
        .max()
        .unwrap_or(0);
    if bot_position <= role.position {
        return Ok(Some(format!(
            "I can't assign {}. Move my role above it in Server Settings > Roles.",
            role.mention()
        )));
    }

    Ok(None)
}

/// Saves or clears the log channel
async fn set_log_channel(
    ctx: &Context,
    state: &AppState,
    guild_id: GuildId,
    channel_id: Option<ChannelId>,
) -> Result<String, Error> {
    let mut conn = state.redis.clone();
    let key = format!("guild:{}:log_channel", guild_id);

    let Some(channel_id) = channel_id else {
        let _: () = conn.del(&key).await?;
        return Ok("Log channel removed.".to_string());
    };

    let Ok(Channel::GuildViewable(channel)) = ctx.http.get_channel(channel_id.widen()).await else {
        return Ok(format!("I can't see {}.", channel_id.mention()));
    };

    let bot_user_id = ctx.cache.current_user().id;
    let bot_member = guild_id.member(&ctx.http, bot_user_id).await?;
    let can_send = {
        let guild = guild_id
            .to_guild_cached(&ctx.cache)
            .ok_or("Guild not in cache")?;
        guild
            .user_permissions_in(&channel, &bot_member)
            .send_messages()
    };
    if !can_send {
        return Ok(format!(
            "I don't have permission to send messages in {}.",
            channel_id.mention()
        ));
    }

    let _: () = conn.set(&key, channel_id.get()).await?;

    Ok(format!("Log channel set to {}.", channel_id.mention()))
}

/// Creates the selected role mode's roles
async fn save_roles(ctx: &Context, state: &AppState, guild_id: GuildId, user_id: UserId) -> String {
    let session = state
        .role_mode_sessions
        .read()
        .await
        .get(&(guild_id, user_id))
        .cloned();
    let Some(session) = session else {
        return "That role mode selection expired. Choose a role mode again.".to_string();
    };
    if let Err(message) = session.validate() {
        return message.to_string();
    }

    let mut conn = state.redis.clone();
    let created_roles = match session
        .save_and_create_roles(&ctx.http, guild_id, &mut conn)
        .await
    {
        Ok(roles) => roles,
        Err(e) => return format!("Failed to set up roles: {}", e),
    };

    state
        .role_mode_sessions
        .write()
        .await
        .remove(&(guild_id, user_id));

    let roles = created_roles
        .iter()
        .map(|(_, role_id)| role_id.mention().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("Role mode saved. Verified members now get {}.", roles)
}

/// Confirmation step for a role mode that creates roles
fn role_mode_view(mode: &str) -> EditInteractionResponse<'static> {
    let mut components = Vec::new();

    if mode == "custom" {
        let options = [
            ("Undergrad", "level:undergrad"),
            ("Graduate", "level:graduate"),
            ("First-Year", "class:first-year"),
            ("Sophomore", "class:sophomore"),
            ("Junior", "class:junior"),
            ("Senior", "class:senior"),
            ("Fifth-Year Senior", "class:fifth-year"),
            ("Masters", "class:masters"),
            ("Doctoral", "class:doctoral"),
        ]
        .into_iter()
        .map(|(name, value)| CreateSelectMenuOption::new(name, value))
        .collect::<Vec<_>>();

        components.push(text("# Custom Role Mode"));
        components.push(text("Choose which level and class roles to create."));
        components.push(CreateContainerComponent::ActionRow(
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new(
                    CUSTOM_ROLES,
                    CreateSelectMenuKind::String {
                        options: options.into(),
                    },
                )
                .min_values(1)
                .max_values(9)
                .placeholder("Roles to create"),
            ),
        ));
    } else {
        let (title, roles): (&str, &[&str]) = if mode == "levels" {
            ("# Levels Role Mode", &["Undergrad", "Graduate"])
        } else {
            (
                "# Classes Role Mode",
                &[
                    "First-Year",
                    "Sophomore",
                    "Junior",
                    "Senior",
                    "Fifth-Year Senior",
                    "Masters",
                    "Doctoral",
                ],
            )
        };
        let list = roles
            .iter()
            .map(|name| format!("* {}", name))
            .collect::<Vec<_>>()
            .join("\n");

        components.push(text(title));
        components.push(text(format!("Saving creates these roles:\n{}", list)));
    }

    components.push(CreateContainerComponent::ActionRow(
        CreateActionRow::Buttons(
            vec![
                CreateButton::new(SAVE_ROLES)
                    .label("Save")
                    .style(ButtonStyle::Primary),
                CreateButton::new(BACK)
                    .label("Back")
                    .style(ButtonStyle::Secondary),
            ]
            .into(),
        ),
    ));

    EditInteractionResponse::new()
        .components(vec![CreateComponent::Container(CreateContainer::new(
            components,
        ))])
        .flags(MessageFlags::IS_COMPONENTS_V2)
}

/// Renders the config panel with an optional notice
async fn render_panel(
    ctx: &Context,
    state: &AppState,
    guild_id: GuildId,
    notice: Option<String>,
) -> Result<EditInteractionResponse<'static>, Error> {
    let mut conn = state.redis.clone();
    let guild_config = load_guild_config(&ctx.http, &mut conn, guild_id).await?;
    let roles = guild_id.roles(&ctx.http).await?;

    let unverified_role = conn
        .get::<_, Option<String>>(format!("guild:{}:role:unverified", guild_id))
        .await?
        .and_then(|id| id.parse::<u64>().ok())
        .map(RoleId::new);
    let existing_role = |role: Option<RoleId>| role.filter(|id| roles.contains_key(id));
    let verified_role = existing_role(guild_config.verified_role);
    let unverified_role = existing_role(unverified_role);

    let log_channel = match guild_config.log_channel {
        Some(channel_id) if ctx.http.get_channel(channel_id.widen()).await.is_ok() => {
            Some(channel_id)
        }
        _ => None,
    };

    let mut components = vec![text("# Configuration")];
    if let Some(notice) = notice {
        components.push(text(notice));
    }

    components.extend([
        text("### Verified Role\nGiven to members when they verify."),
        role_select(VERIFIED_ROLE, verified_role, 1, "Choose the verified role"),
        text("### Unverified Role\nGiven to members when they join, until they verify."),
        role_select(UNVERIFIED_ROLE, unverified_role, 0, "No unverified role"),
        text("### Log Channel\nWhere verification events are posted."),
        CreateContainerComponent::ActionRow(CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                LOG_CHANNEL,
                CreateSelectMenuKind::Channel {
                    channel_types: Some(vec![ChannelType::Text, ChannelType::News].into()),
                    default_channels: log_channel.map(|id| vec![id.widen()].into()),
                },
            )
            .min_values(0)
            .placeholder("No log channel"),
        )),
        text("### Role Mode\nWhich level and class roles verified members get."),
        role_mode_select(&guild_config.mode),
        CreateContainerComponent::Separator(CreateSeparator::new().divider(true)),
        text(verification_stats(ctx, guild_id, verified_role)),
    ]);

    Ok(EditInteractionResponse::new()
        .components(vec![CreateComponent::Container(CreateContainer::new(
            components,
        ))])
        .flags(MessageFlags::IS_COMPONENTS_V2))
}

fn text(content: impl Into<String>) -> CreateContainerComponent<'static> {
    CreateContainerComponent::TextDisplay(CreateTextDisplay::new(content.into()))
}

fn role_select(
    custom_id: &'static str,
    current: Option<RoleId>,
    min_values: u8,
    placeholder: &'static str,
) -> CreateContainerComponent<'static> {
    CreateContainerComponent::ActionRow(CreateActionRow::SelectMenu(
        CreateSelectMenu::new(
            custom_id,
            CreateSelectMenuKind::Role {
                default_roles: current.map(|id| vec![id].into()),
            },
        )
        .min_values(min_values)
        .placeholder(placeholder),
    ))
}

fn role_mode_select(mode: &RoleMode) -> CreateContainerComponent<'static> {
    let option = |label: &'static str, description: &'static str, value: RoleMode| {
        CreateSelectMenuOption::new(label, value.as_str().to_string())
            .description(description)
            // Custom stays unselected so picking it again reopens the role choice
            .default_selection(*mode == value && value != RoleMode::Custom)
    };

    CreateContainerComponent::ActionRow(CreateActionRow::SelectMenu(
        CreateSelectMenu::new(
            ROLE_MODE,
            CreateSelectMenuKind::String {
                options: vec![
                    option("None", "Only assign the verified role", RoleMode::None),
                    option("Levels", "Undergrad and Graduate", RoleMode::Levels),
                    option("Classes", "First-Year through Doctoral", RoleMode::Classes),
                    option(
                        "Custom",
                        "Choose which levels and classes",
                        RoleMode::Custom,
                    ),
                ]
                .into(),
            },
        )
        .placeholder("Choose a role mode"),
    ))
}

fn verification_stats(ctx: &Context, guild_id: GuildId, verified_role: Option<RoleId>) -> String {
    let Some(role_id) = verified_role else {
        return "Choose a verified role to see how many members have verified.".to_string();
    };

    let (verified_count, total_members) =
        count_guild_members_with_role_cached(guild_id, &ctx.cache, role_id);
    let cache_loading = guild_id.to_guild_cached(&ctx.cache).is_some_and(|g| {
        g.members.len() < usize::try_from(g.member_count.get()).unwrap_or(usize::MAX) / 2
    });

    format!(
        "Verified Users: {}/{} (total includes bots)\n{}\n{} users still need to verify{}",
        verified_count,
        total_members,
        generate_progress_bar(verified_count, total_members, 20),
        total_members.saturating_sub(verified_count),
        if cache_loading {
            "\n*(member cache still loading, count may be low briefly)*"
        } else {
            ""
        }
    )
}
