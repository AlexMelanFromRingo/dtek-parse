//! DTEK Discord Bot
//!
//! Same data and subscription model as the Telegram bot:
//! - `/dtek` group picker, `/dtek_група` with autocomplete
//! - `/dtek_адреса` with autocomplete for city / street / house: group of the house and
//!   the emergency-outage info from the DTEK site
//! - subscriptions to groups and addresses (DM notifications), `/dtek_підписки` editor
//!
//! Environment variables:
//! - DISCORD_TOKEN (required)
//! - DATABASE_URL: bot database (default: sqlite:discord_bot.db?mode=rwc)
//! - DTEK_SOURCE (`direct` | `db`), SCHEDULE_DB_URL: shared store (see the library docs)

use dtek_parse::address::{AddressKey, StreetCatalog, StreetHouses};
use dtek_parse::client::{DataClient, DataConfig};
use dtek_parse::groups;
use dtek_parse::model::kyiv_today;
use dtek_parse::notify::{Notifier, OutKind};
use dtek_parse::render::{self, DiscordMd, Markup};
use dtek_parse::store::connect_sqlite;
use dtek_parse::subs::{AddAddress, SubscriptionDb};
use poise::serenity_prelude as serenity;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Context<'a> = poise::Context<'a, Data, Error>;

const CONSUMER: &str = "discord";
const STREET_MAX_AGE: Duration = Duration::from_secs(10 * 60);
const STREET_WAIT: Duration = Duration::from_secs(30);
const EMBED_COLOR: u32 = 0x3498db;
const ALERT_COLOR: u32 = 0xe74c3c;

#[derive(Clone)]
pub struct Data {
    data: Arc<DataClient>,
    subs: SubscriptionDb,
    notifier: Arc<Notifier>,
}

// ═══════════════════════════════════════════════════════════════════════════
// HELPERS
// ═══════════════════════════════════════════════════════════════════════════

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

fn embed(title: &str, description: &str, color: u32) -> serenity::CreateEmbed {
    serenity::CreateEmbed::new()
        .title(truncate(title, 250))
        .description(truncate(description, 4000))
        .color(color)
}

async fn group_embed(d: &Data, group: &str) -> serenity::CreateEmbed {
    let s = d.data.schedules().await;
    let title = groups::display_name(group, &s.group_names);
    let stale = d.data.schedule_staleness(&DiscordMd).await;
    match s.schedules.get(group) {
        Some(data) => embed(
            &format!("⚡ {}", title),
            &match stale {
                Some(note) => format!(
                    "{}\n\n{}",
                    note,
                    render::render_days(&DiscordMd, data, &kyiv_today(), &Default::default())
                ),
                None => render::render_days(&DiscordMd, data, &kyiv_today(), &Default::default()),
            },
            EMBED_COLOR,
        )
        .footer(serenity::CreateEmbedFooter::new(format!(
            "🕐 Графік ДТЕК від {}",
            s.fact_update
        ))),
        None => embed(
            &format!("⚠️ {}", title),
            "Для цієї черги немає даних у поточних графіках ДТЕК. Перевірте свою адресу: `/dtek_адреса`.",
            ALERT_COLOR,
        ),
    }
}

async fn address_embed(
    d: &Data,
    key: &AddressKey,
    sh: &StreetHouses,
    house: &str,
) -> serenity::CreateEmbed {
    let info = &sh.houses[house];
    let cek = d.data.cek_text().await;
    let mut text =
        render::render_house(&DiscordMd, key, info, &sh.update_timestamp, cek.as_deref());
    if let Some(note) =
        render::address_staleness_note(&DiscordMd, sh.fetched_at, chrono::Utc::now().timestamp())
    {
        text = format!("{}\n\n{}", note, text);
    }
    let s = d.data.schedules().await;
    for g in &info.groups {
        if let Some(data) = s.schedules.get(g) {
            text.push_str(&format!(
                "\n**{}**\n{}",
                DiscordMd.esc(&groups::display_name(g, &s.group_names)),
                render::render_days(&DiscordMd, data, &kyiv_today(), &Default::default())
            ));
        }
    }
    let color = if info.has_outage() {
        ALERT_COLOR
    } else {
        EMBED_COLOR
    };
    embed("🏠 Адреса", &text, color)
}

fn string_option(interaction: &serenity::CommandInteraction, name: &str) -> Option<String> {
    interaction
        .data
        .options
        .iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            serenity::CommandDataOptionValue::String(s) => Some(s.clone()),
            serenity::CommandDataOptionValue::Autocomplete { value, .. } => Some(value.clone()),
            _ => None,
        })
}

fn option_from_ctx(ctx: Context<'_>, name: &str) -> Option<String> {
    match ctx {
        poise::Context::Application(actx) => string_option(actx.interaction, name),
        _ => None,
    }
}

fn resolve_city(cat: &StreetCatalog, input: &str) -> Option<usize> {
    cat.city_index(input).or_else(|| cat.best_city(input))
}

fn resolve_street(cat: &StreetCatalog, ci: usize, input: &str) -> Option<usize> {
    if cat.city_without_streets(ci) {
        return Some(0);
    }
    cat.street_index(ci, input)
        .or_else(|| cat.best_street(ci, input))
}

fn street_name(cat: &StreetCatalog, ci: usize, si: usize) -> String {
    if cat.city_without_streets(ci) {
        String::new()
    } else {
        cat.street(ci, si).unwrap_or_default().to_string()
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// AUTOCOMPLETE
// ═══════════════════════════════════════════════════════════════════════════

async fn ac_group(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let s = ctx.data().data.schedules().await;
    let mut ids: Vec<String> = s.schedules.keys().cloned().collect();
    groups::sort_groups(&mut ids);
    let p = partial.trim().to_lowercase();
    let choices = ids
        .into_iter()
        .filter(|g| {
            p.is_empty()
                || groups::short_label(g).to_lowercase().starts_with(&p)
                || g.to_lowercase().contains(&p)
        })
        .take(25)
        .map(|g| serenity::AutocompleteChoice::new(groups::display_name(&g, &s.group_names), g))
        .collect();
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

async fn ac_city(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let Some(cat) = ctx.data().data.catalog().await else {
        return serenity::CreateAutocompleteResponse::new();
    };
    let choices = if partial.trim().is_empty() {
        vec![]
    } else {
        cat.search_cities(partial, 25)
            .into_iter()
            .map(|ci| {
                serenity::AutocompleteChoice::new(
                    truncate(&cat.cities[ci], 100),
                    truncate(&cat.cities[ci], 100),
                )
            })
            .collect()
    };
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

async fn ac_street(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let Some(cat) = ctx.data().data.catalog().await else {
        return serenity::CreateAutocompleteResponse::new();
    };
    let Some(ci) = option_from_ctx(ctx, "місто").and_then(|c| resolve_city(&cat, &c)) else {
        return serenity::CreateAutocompleteResponse::new();
    };
    if cat.city_without_streets(ci) {
        return serenity::CreateAutocompleteResponse::new()
            .set_choices(vec![serenity::AutocompleteChoice::new("(без вулиці)", "-")]);
    }
    let found = if partial.trim().is_empty() {
        (0..cat.streets[ci].len().min(25)).collect()
    } else {
        cat.search_streets(ci, partial, 25)
    };
    let choices = found
        .into_iter()
        .map(|si| {
            let s = truncate(&cat.streets[ci][si], 100);
            serenity::AutocompleteChoice::new(s.clone(), s)
        })
        .collect();
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

async fn ac_house(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let d = ctx.data();
    let Some(cat) = d.data.catalog().await else {
        return serenity::CreateAutocompleteResponse::new();
    };
    let Some(ci) = option_from_ctx(ctx, "місто").and_then(|c| resolve_city(&cat, &c)) else {
        return serenity::CreateAutocompleteResponse::new();
    };
    let street_input = option_from_ctx(ctx, "вулиця").unwrap_or_default();
    let Some(si) = resolve_street(&cat, ci, &street_input) else {
        return serenity::CreateAutocompleteResponse::new();
    };
    let city = cat.cities[ci].clone();
    let street = street_name(&cat, ci, si);
    // Must answer within 3 s: use the cache and queue a refresh in the background.
    let cached = d
        .data
        .prefetch_street(&city, &street, Duration::from_secs(24 * 3600))
        .await
        .ok()
        .flatten();
    let choices = match cached {
        Some(sh) => sh
            .suggest_houses(partial, 25)
            .into_iter()
            .map(|h| {
                let g = render::groups_label(&sh.houses[h].groups);
                serenity::AutocompleteChoice::new(format!("{} (черга {})", h, g), h.clone())
            })
            .collect(),
        None => vec![serenity::AutocompleteChoice::new(
            "⏳ Завантажую список будинків… введіть номер вручну",
            if partial.is_empty() {
                "?".to_string()
            } else {
                partial.to_string()
            },
        )],
    };
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

// ═══════════════════════════════════════════════════════════════════════════
// COMMANDS
// ═══════════════════════════════════════════════════════════════════════════

fn group_picker(ids: &[String]) -> Vec<serenity::CreateActionRow> {
    ids.chunks(25)
        .take(5)
        .enumerate()
        .map(|(i, chunk)| {
            let options = chunk
                .iter()
                .map(|g| serenity::CreateSelectMenuOption::new(groups::short_label(g), g.clone()))
                .collect();
            serenity::CreateActionRow::SelectMenu(
                serenity::CreateSelectMenu::new(
                    format!("dtek_pick:{}", i),
                    serenity::CreateSelectMenuKind::String { options },
                )
                .placeholder("Оберіть чергу"),
            )
        })
        .collect()
}

fn group_buttons(group: &str, subscribed: bool) -> Vec<serenity::CreateActionRow> {
    let b = if subscribed {
        serenity::CreateButton::new(format!("dug:{}", group))
            .label("🔕 Відписатися")
            .style(serenity::ButtonStyle::Secondary)
    } else {
        serenity::CreateButton::new(format!("dsg:{}", group))
            .label("🔔 Підписатися")
            .style(serenity::ButtonStyle::Primary)
    };
    vec![serenity::CreateActionRow::Buttons(vec![b])]
}

/// Вибрати чергу та переглянути графік
#[poise::command(slash_command, rename = "dtek")]
async fn dtek_interactive(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer().await?;
    let s = ctx
        .data()
        .data
        .wait_for_schedules(Duration::from_secs(20))
        .await;
    let mut ids: Vec<String> = s.schedules.keys().cloned().collect();
    groups::sort_groups(&mut ids);
    if ids.is_empty() {
        ctx.say("⏳ Дані ще завантажуються, спробуйте за хвилину.")
            .await?;
        return Ok(());
    }
    ctx.send(
        poise::CreateReply::default()
            .content(format!(
                "⚡ **Оберіть чергу** ({} черг, графік ДТЕК від {})",
                ids.len(),
                s.fact_update
            ))
            .components(group_picker(&ids)),
    )
    .await?;
    Ok(())
}

/// Графік за чергою
#[poise::command(slash_command, rename = "dtek_група")]
async fn dtek_group(
    ctx: Context<'_>,
    #[description = "Черга (напр. 14.1)"]
    #[autocomplete = "ac_group"]
    group: String,
) -> Result<(), Error> {
    ctx.defer().await?;
    let id = groups::normalize_group_input(&group).unwrap_or(group);
    let user = ctx.author().id.get() as i64;
    let subscribed = ctx.data().subs.user_groups(user).await?.contains(&id);
    ctx.send(
        poise::CreateReply::default()
            .embed(group_embed(ctx.data(), &id).await)
            .components(group_buttons(&id, subscribed)),
    )
    .await?;
    Ok(())
}

/// Пошук за адресою: черга будинку та аварійні відключення
#[poise::command(slash_command, rename = "dtek_адреса")]
async fn dtek_address(
    ctx: Context<'_>,
    #[description = "Населений пункт"]
    #[autocomplete = "ac_city"]
    #[rename = "місто"]
    city: String,
    #[description = "Вулиця"]
    #[autocomplete = "ac_street"]
    #[rename = "вулиця"]
    street: String,
    #[description = "Будинок"]
    #[autocomplete = "ac_house"]
    #[rename = "будинок"]
    house: String,
) -> Result<(), Error> {
    ctx.defer().await?;
    let d = ctx.data();
    let Some(cat) = d.data.catalog().await else {
        ctx.say("⏳ Довідник адрес ще завантажується, спробуйте за хвилину.")
            .await?;
        return Ok(());
    };
    let Some(ci) = resolve_city(&cat, &city) else {
        ctx.say(format!("🤷 Населений пункт «{}» не знайдено.", city))
            .await?;
        return Ok(());
    };
    let Some(si) = resolve_street(&cat, ci, &street) else {
        ctx.say(format!(
            "🤷 Вулицю «{}» у {} не знайдено.",
            street, cat.cities[ci]
        ))
        .await?;
        return Ok(());
    };
    let city_name = cat.cities[ci].clone();
    let street = street_name(&cat, ci, si);
    let sh = match d
        .data
        .street_houses(&city_name, &street, STREET_MAX_AGE, STREET_WAIT)
        .await
    {
        Ok(sh) => sh,
        Err(e) => {
            ctx.say(format!("❌ Не вдалося отримати дані ДТЕК: {}", e))
                .await?;
            return Ok(());
        }
    };
    let Some(house_name) = sh.find_house(&house).cloned() else {
        let hints: Vec<String> = sh.suggest_houses(&house, 15).into_iter().cloned().collect();
        ctx.say(format!(
            "🤷 Будинку «{}» немає у списку ДТЕК. {}",
            house,
            if hints.is_empty() {
                String::new()
            } else {
                format!("Схожі: {}", hints.join(", "))
            }
        ))
        .await?;
        return Ok(());
    };
    let key = AddressKey::new(&city_name, &street, &house_name);
    let user = ctx.author().id.get() as i64;
    let button = match d.subs.find_address_sub(user, &key).await? {
        Some(s) => serenity::CreateButton::new(format!("dsu:{}", s.id))
            .label("🔕 Відписатися від адреси")
            .style(serenity::ButtonStyle::Secondary),
        None => serenity::CreateButton::new(truncate(
            &format!("dsa:{}:{}:{}:{}", cat.tag(), ci, si, house_name),
            100,
        ))
        .label("🔔 Підписатися на адресу (DM)")
        .style(serenity::ButtonStyle::Primary),
    };
    ctx.send(
        poise::CreateReply::default()
            .embed(address_embed(d, &key, &sh, &house_name).await)
            .components(vec![serenity::CreateActionRow::Buttons(vec![button])]),
    )
    .await?;
    Ok(())
}

async fn editor_reply(
    d: &Data,
    user: i64,
) -> Result<(String, Vec<serenity::CreateActionRow>), Error> {
    let user_groups = d.subs.user_groups(user).await?;
    let addresses = d.subs.user_addresses(user).await?;
    let s = d.data.schedules().await;
    let mut text =
        String::from("⚙️ **Ваші підписки** (сповіщення приходять у приватні повідомлення)\n");
    if user_groups.is_empty() && addresses.is_empty() {
        text.push_str(
            "\nПідписок немає. Додайте: `/dtek_група` або `/dtek_адреса` → кнопка «Підписатися».",
        );
    }
    let mut buttons: Vec<serenity::CreateButton> = Vec::new();
    if !user_groups.is_empty() {
        text.push_str("\n**Черги:**\n");
        for g in &user_groups {
            let stale = !s.schedules.is_empty() && !s.schedules.contains_key(g);
            text.push_str(&format!(
                "• {}{}\n",
                groups::short_label(g),
                if stale {
                    " — ⚠️ немає в поточних графіках"
                } else {
                    ""
                }
            ));
            buttons.push(
                serenity::CreateButton::new(format!("dsd:g:{}", g))
                    .label(format!("❌ {}", groups::short_label(g)))
                    .style(if stale {
                        serenity::ButtonStyle::Danger
                    } else {
                        serenity::ButtonStyle::Secondary
                    }),
            );
        }
    }
    if !addresses.is_empty() {
        text.push_str("\n**Адреси:**\n");
        for a in &addresses {
            text.push_str(&format!("• {}\n", DiscordMd.esc(&a.key.display())));
            buttons.push(
                serenity::CreateButton::new(format!("dsd:a:{}", a.id))
                    .label(truncate(
                        &format!("❌ {}, {}", a.key.street, a.key.house),
                        80,
                    ))
                    .style(serenity::ButtonStyle::Secondary),
            );
        }
    }
    let rows = buttons
        .chunks(5)
        .take(5)
        .map(|c| serenity::CreateActionRow::Buttons(c.to_vec()))
        .collect();
    Ok((text, rows))
}

/// Редагувати підписки (черги та адреси)
#[poise::command(slash_command, rename = "dtek_підписки", ephemeral)]
async fn dtek_subs(ctx: Context<'_>) -> Result<(), Error> {
    let (text, rows) = editor_reply(ctx.data(), ctx.author().id.get() as i64).await?;
    ctx.send(
        poise::CreateReply::default()
            .content(text)
            .components(rows)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Підписатися на чергу (сповіщення в DM)
#[poise::command(slash_command, rename = "dtek_встановити")]
async fn dtek_set_favorite(
    ctx: Context<'_>,
    #[description = "Черга"]
    #[autocomplete = "ac_group"]
    group: String,
) -> Result<(), Error> {
    let id = groups::normalize_group_input(&group).unwrap_or(group);
    let user = ctx.author().id.get() as i64;
    ctx.data().subs.subscribe_group(user, user, &id).await?;
    ctx.say(format!(
        "✅ Підписано на **{}**. Сповіщення про зміни прийдуть у DM.",
        groups::short_label(&id)
    ))
    .await?;
    Ok(())
}

/// Графіки за моїми підписками
#[poise::command(slash_command, rename = "dtek_моя")]
async fn dtek_my(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer().await?;
    let d = ctx.data();
    let user = ctx.author().id.get() as i64;
    let user_groups = d.subs.user_groups(user).await?;
    let addresses = d.subs.user_addresses(user).await?;
    if user_groups.is_empty() && addresses.is_empty() {
        ctx.say("📭 Підписок немає: `/dtek_група`, `/dtek_адреса` або `/dtek_встановити`.")
            .await?;
        return Ok(());
    }
    let mut embeds = Vec::new();
    for g in &user_groups {
        embeds.push(group_embed(d, g).await);
    }
    for a in &addresses {
        match d
            .data
            .street_houses(&a.key.city, &a.key.street, STREET_MAX_AGE, STREET_WAIT)
            .await
        {
            Ok(sh) => match sh.find_house(&a.key.house) {
                Some(h) => embeds.push(address_embed(d, &a.key, &sh, &h.clone()).await),
                None => embeds.push(embed(
                    "⚠️ Адреса",
                    &format!("{} — будинку немає у списку ДТЕК", a.key.display()),
                    ALERT_COLOR,
                )),
            },
            Err(e) => embeds.push(embed(
                "⚠️ Адреса",
                &format!("{}: {}", a.key.display(), e),
                ALERT_COLOR,
            )),
        }
    }
    for chunk in embeds.chunks(10) {
        let mut reply = poise::CreateReply::default();
        for e in chunk {
            reply = reply.embed(e.clone());
        }
        ctx.send(reply).await?;
    }
    Ok(())
}

/// Стан бота
#[poise::command(slash_command, rename = "dtek_статус")]
async fn dtek_status(ctx: Context<'_>) -> Result<(), Error> {
    let st = ctx.data().data.status().await;
    let (users, g, a) = ctx.data().subs.counts().await?;
    let age = if st.checked_at > 0 {
        format!(
            "{} хв тому",
            (chrono::Utc::now().timestamp() - st.checked_at) / 60
        )
    } else {
        "ще не перевірявся".into()
    };
    ctx.say(format!(
        "📊 Джерело: {}\nГрафік ДТЕК від: {}\nПеревірено: {}\nЧерг: {} | Населених пунктів: {}\nПідписки: {} користувачів, {} черг, {} адрес",
        st.mode.describe(),
        st.fact_update,
        age,
        st.groups,
        st.catalog_size,
        users,
        g,
        a
    ))
    .await?;
    Ok(())
}

/// Примусово перевірити оновлення (тільки адміни)
#[poise::command(
    slash_command,
    rename = "dtek_очистити",
    required_permissions = "ADMINISTRATOR"
)]
async fn dtek_clear_cache(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer().await?;
    let before = ctx.data().data.schedules().await.checked_at;
    ctx.data().data.request_refresh().await?;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = ctx.data().data.reload().await;
        if ctx.data().data.schedules().await.checked_at > before {
            ctx.say("✅ Дані перевірено").await?;
            return Ok(());
        }
    }
    ctx.say("⏳ Запит надіслано, дані оновляться найближчим часом")
        .await?;
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// COMPONENTS
// ═══════════════════════════════════════════════════════════════════════════

async fn reply_ephemeral(
    ctx: &serenity::Context,
    i: &serenity::ComponentInteraction,
    text: &str,
) -> Result<(), Error> {
    i.create_response(
        ctx,
        serenity::CreateInteractionResponse::Message(
            serenity::CreateInteractionResponseMessage::new()
                .content(text)
                .ephemeral(true),
        ),
    )
    .await?;
    Ok(())
}

async fn handle_component(
    ctx: &serenity::Context,
    i: &serenity::ComponentInteraction,
    d: &Data,
) -> Result<(), Error> {
    let id = i.data.custom_id.as_str();
    let user = i.user.id.get() as i64;
    let parts: Vec<&str> = id.split(':').collect();
    match parts[0] {
        "dtek_pick" => {
            let serenity::ComponentInteractionDataKind::StringSelect { values } = &i.data.kind
            else {
                return Ok(());
            };
            let Some(group) = values.first() else {
                return Ok(());
            };
            let subscribed = d.subs.user_groups(user).await?.contains(group);
            i.create_response(
                ctx,
                serenity::CreateInteractionResponse::Message(
                    serenity::CreateInteractionResponseMessage::new()
                        .embed(group_embed(d, group).await)
                        .components(group_buttons(group, subscribed)),
                ),
            )
            .await?;
        }
        "dsg" | "dug" => {
            let group = parts[1..].join(":");
            if parts[0] == "dsg" {
                d.subs.subscribe_group(user, user, &group).await?;
                reply_ephemeral(
                    ctx,
                    i,
                    &format!(
                        "✅ Підписано на {}. Сповіщення прийдуть у DM.",
                        groups::short_label(&group)
                    ),
                )
                .await?;
            } else {
                d.subs.unsubscribe_group(user, &group).await?;
                reply_ephemeral(
                    ctx,
                    i,
                    &format!("🔕 Відписано від {}", groups::short_label(&group)),
                )
                .await?;
            }
        }
        "dsa" => {
            let (Some(tag), Some(ci), Some(si)) = (
                parts.get(1),
                parts.get(2).and_then(|v| v.parse::<usize>().ok()),
                parts.get(3).and_then(|v| v.parse::<usize>().ok()),
            ) else {
                return reply_ephemeral(ctx, i, "Некоректна кнопка").await;
            };
            let house = parts[4..].join(":");
            let Some(cat) = d.data.catalog().await.filter(|c| c.tag() == *tag) else {
                return reply_ephemeral(ctx, i, "Довідник адрес оновився — повторіть пошук").await;
            };
            let Some(city) = cat.city(ci).map(|c| c.to_string()) else {
                return reply_ephemeral(ctx, i, "Застаріла кнопка").await;
            };
            let key = AddressKey::new(&city, &street_name(&cat, ci, si), &house);
            let text = match d.subs.subscribe_address(user, user, &key).await? {
                AddAddress::Added(_) | AddAddress::AlreadyExists(_) => {
                    if let Ok(Some(sh)) = d.data.cached_street(&key.city, &key.street).await
                        && let Some(h) = sh.find_house(&key.house)
                        && d.subs.address_snapshot(&key).await?.is_none()
                    {
                        d.subs.save_address_snapshot(&key, &sh.houses[h]).await?;
                    }
                    let _ = d.notifier.sync_watch_list().await;
                    format!(
                        "✅ Підписано на {}. Сповіщення прийдуть у DM.",
                        key.display()
                    )
                }
                AddAddress::LimitReached => {
                    "Досягнуто ліміт адрес. Видаліть зайві: `/dtek_підписки`.".to_string()
                }
            };
            reply_ephemeral(ctx, i, &text).await?;
        }
        "dsu" => {
            let removed = d
                .subs
                .unsubscribe_address(
                    user,
                    parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(-1),
                )
                .await?;
            let _ = d.notifier.sync_watch_list().await;
            reply_ephemeral(
                ctx,
                i,
                if removed {
                    "🔕 Відписано від адреси"
                } else {
                    "Підписки вже немає"
                },
            )
            .await?;
        }
        "dsd" => {
            match parts.get(1).copied() {
                Some("g") => {
                    d.subs
                        .unsubscribe_group(user, &parts[2..].join(":"))
                        .await?;
                }
                Some("a") => {
                    d.subs
                        .unsubscribe_address(
                            user,
                            parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(-1),
                        )
                        .await?;
                    let _ = d.notifier.sync_watch_list().await;
                }
                _ => {}
            }
            let (text, rows) = editor_reply(d, user).await?;
            i.create_response(
                ctx,
                serenity::CreateInteractionResponse::UpdateMessage(
                    serenity::CreateInteractionResponseMessage::new()
                        .content(text)
                        .components(rows),
                ),
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// NOTIFICATIONS (DM)
// ═══════════════════════════════════════════════════════════════════════════

async fn notifier_loop(http: Arc<serenity::Http>, d: Arc<Data>) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        match d.notifier.tick(&DiscordMd).await {
            Ok(messages) => {
                for o in messages {
                    let mut msg = serenity::CreateMessage::new().embed(embed(
                        "🔔 DTEK",
                        &o.text,
                        EMBED_COLOR,
                    ));
                    match &o.kind {
                        OutKind::Address { sub_id } => {
                            msg = msg.components(vec![serenity::CreateActionRow::Buttons(vec![
                                serenity::CreateButton::new(format!("dsu:{}", sub_id))
                                    .label("🔕 Відписатися")
                                    .style(serenity::ButtonStyle::Secondary),
                            ])]);
                        }
                        OutKind::StaleGroup { group } => {
                            msg = msg
                                .content("Знайдіть свою адресу: `/dtek_адреса`")
                                .components(vec![serenity::CreateActionRow::Buttons(vec![
                                    serenity::CreateButton::new(format!("dsd:g:{}", group))
                                        .label(format!("🗑 Видалити {}", groups::short_label(group)))
                                        .style(serenity::ButtonStyle::Danger),
                                ])]);
                        }
                        OutKind::Schedule { .. } => {}
                    }
                    let user = serenity::UserId::new(o.user_id as u64);
                    let result = async {
                        let channel = user.create_dm_channel(http.as_ref()).await?;
                        channel.send_message(http.as_ref(), msg).await
                    }
                    .await;
                    if let Err(e) = result {
                        warn!("DM to {} failed: {}", o.user_id, e);
                    }
                    // DMs fail mostly for permanent reasons (closed DMs): record anyway
                    if let Err(e) = d.notifier.confirm(&o).await {
                        error!("Failed to record delivery: {}", e);
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
            Err(e) => error!("Notifier tick failed: {}", e),
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Migrate v0.2 favorites (`user_groups`) into group subscriptions.
async fn migrate_favorites(subs: &SubscriptionDb) {
    let exists =
        sqlx::query("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'user_groups'")
            .fetch_optional(subs.pool())
            .await
            .ok()
            .flatten()
            .is_some();
    if !exists {
        return;
    }
    let result = sqlx::query(
        "INSERT OR IGNORE INTO subscriptions (user_id, chat_id, group_name)
         SELECT user_id, user_id, favorite_group FROM user_groups",
    )
    .execute(subs.pool())
    .await;
    match result {
        Ok(r) if r.rows_affected() > 0 => info!(
            "Migrated {} favorite groups into subscriptions",
            r.rows_affected()
        ),
        Ok(_) => {}
        Err(e) => warn!("Favorite migration failed: {}", e),
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    dtek_parse::init_logging("info,discord_bot=info,dtek_parse=info,serenity=warn,sqlx=warn");
    let token = std::env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN not set");
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:discord_bot.db?mode=rwc".to_string());

    let db = connect_sqlite(&database_url, 5).await?;
    let subs = SubscriptionDb::open(db).await?;
    migrate_favorites(&subs).await;
    let data = DataClient::start(DataConfig::from_env(&database_url, "discord-bot")?).await?;
    let notifier = Arc::new(Notifier::new(data.clone(), subs.clone(), CONSUMER));
    let shared = Data {
        data,
        subs,
        notifier,
    };
    let framework_data = shared.clone();

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                dtek_interactive(),
                dtek_group(),
                dtek_address(),
                dtek_subs(),
                dtek_set_favorite(),
                dtek_my(),
                dtek_status(),
                dtek_clear_cache(),
            ],
            event_handler: |framework, event| {
                Box::pin(async move {
                    if let serenity::FullEvent::InteractionCreate { interaction } = event
                        && let Some(component) = interaction.as_message_component()
                        && let Err(e) = handle_component(
                            framework.serenity_context,
                            component,
                            framework.user_data,
                        )
                        .await
                    {
                        error!("Component error: {}", e);
                    }
                    Ok(())
                })
            },
            on_error: |err| {
                Box::pin(async move {
                    error!("Command error: {}", err);
                    let _ = poise::builtins::on_error(err).await;
                })
            },
            ..Default::default()
        })
        .setup(move |ctx, _ready, framework| {
            Box::pin(async move {
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                info!("Bot ready");
                Ok(framework_data)
            })
        })
        .build();

    let intents = serenity::GatewayIntents::non_privileged();
    let mut client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await?;
    tokio::spawn(notifier_loop(client.http.clone(), Arc::new(shared)));

    client.start().await?;
    Ok(())
}
