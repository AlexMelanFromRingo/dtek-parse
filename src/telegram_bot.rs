//! DTEK Telegram Bot
//!
//! - Schedules for any outage group (paginated grid, natural sort, any number of groups)
//! - Address search (city → street → house) with the group of the house and the
//!   emergency-outage info DTEK shows in the yellow box
//! - Subscriptions to groups and addresses, with an editor to remove stale ones
//! - Notifications: schedule changes, outage info changes for addresses (the update
//!   timestamp alone never pings anyone), one-time notice when a subscribed group vanishes
//!
//! Environment variables:
//! - TELOXIDE_TOKEN: Telegram bot token (required)
//! - DATABASE_URL: bot SQLite database (default: sqlite:dtek_bot.db?mode=rwc)
//! - DTEK_SOURCE: `direct` (default) or `db`; SCHEDULE_DB_URL: shared schedule store
//! - SCHEDULE_REFRESH_MINUTES / UPDATE_CHECK_MINUTES / ADDRESS_REFRESH_MINUTES (producer)
//! - STALE_GROUP_GRACE_MINUTES: delay before the "group vanished" notice (default 30)

use anyhow::Result;
use dtek_parse::address::{AddressKey, StreetCatalog, StreetHouses};
use dtek_parse::client::{DataClient, DataConfig};
use dtek_parse::groups;
use dtek_parse::model::{kyiv_format, kyiv_today};
use dtek_parse::notify::{Notifier, OutKind, Outgoing};
use dtek_parse::render::{self, Html, Markup};
use dtek_parse::site::content_hash;
use dtek_parse::store::connect_sqlite;
use dtek_parse::subs::{AddAddress, SubscriptionDb};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use teloxide::prelude::*;
use teloxide::types::{
    ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions,
    MaybeInaccessibleMessage, ParseMode,
};
use teloxide::utils::command::BotCommands;
use teloxide::{ApiError, RequestError};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

const CONSUMER: &str = "telegram";
const GROUPS_PER_ROW: usize = 6;
const GROUPS_PER_PAGE: usize = 36;
const HOUSES_PER_ROW: usize = 6;
const HOUSES_PER_PAGE: usize = 42;
const SEARCH_LIMIT: usize = 8;
/// Address data younger than this is shown without asking DTEK again
const STREET_MAX_AGE: Duration = Duration::from_secs(10 * 60);
/// How long a user waits for a street lookup
const STREET_WAIT: Duration = Duration::from_secs(30);
const DIALOG_TTL: Duration = Duration::from_secs(30 * 60);
const NOTIFY_INTERVAL: Duration = Duration::from_secs(60);
const MAX_MESSAGE_LEN: usize = 4000;

// ═══════════════════════════════════════════════════════════════════════════
// STATE
// ═══════════════════════════════════════════════════════════════════════════

/// What free text from a chat means right now.
#[derive(Clone, Debug)]
enum Await {
    City,
    Street { tag: String, ci: usize },
    House { tag: String, ci: usize, si: usize },
}

struct App {
    data: Arc<DataClient>,
    subs: SubscriptionDb,
    notifier: Notifier,
    dialogs: Mutex<HashMap<i64, (Await, Instant)>>,
}

impl App {
    async fn set_dialog(&self, chat: i64, a: Await) {
        self.dialogs.lock().await.insert(chat, (a, Instant::now()));
    }

    async fn clear_dialog(&self, chat: i64) {
        self.dialogs.lock().await.remove(&chat);
    }

    async fn dialog(&self, chat: i64) -> Option<Await> {
        let mut d = self.dialogs.lock().await;
        d.retain(|_, (_, t)| t.elapsed() < DIALOG_TTL);
        d.get(&chat).map(|(a, _)| a.clone())
    }

    async fn sorted_groups(&self) -> Vec<String> {
        let s = self.data.schedules().await;
        let mut g: Vec<String> = s.schedules.keys().cloned().collect();
        groups::sort_groups(&mut g);
        g
    }

    async fn group_title(&self, group: &str) -> String {
        groups::display_name(group, &self.data.schedules().await.group_names)
    }

    async fn catalog_for(&self, tag: &str) -> Option<Arc<StreetCatalog>> {
        self.data.catalog().await.filter(|c| c.tag() == tag)
    }
}

type AppRef = Arc<App>;

// ═══════════════════════════════════════════════════════════════════════════
// HELPERS
// ═══════════════════════════════════════════════════════════════════════════

fn btn(label: impl Into<String>, data: impl Into<String>) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(label.into(), data.into())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

/// Split long texts on paragraph boundaries.
fn split_message(text: &str) -> Vec<String> {
    if text.len() <= MAX_MESSAGE_LEN {
        return vec![text.to_string()];
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    for para in text.split("\n\n") {
        if !cur.is_empty() && cur.len() + para.len() + 2 > MAX_MESSAGE_LEN {
            parts.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        cur.push_str(para);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

async fn send_html(
    bot: &Bot,
    chat: ChatId,
    text: &str,
    kb: Option<InlineKeyboardMarkup>,
) -> Result<()> {
    let parts = split_message(text);
    let last = parts.len().saturating_sub(1);
    for (i, part) in parts.iter().enumerate() {
        let mut req = bot
            .send_message(chat, part)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview());
        if i == last
            && let Some(kb) = kb.clone()
        {
            req = req.reply_markup(kb);
        }
        req.await?;
    }
    Ok(())
}

/// Edit the callback's message, or send a new one if editing is impossible.
async fn show(bot: &Bot, q: &CallbackQuery, text: &str, kb: InlineKeyboardMarkup) -> Result<()> {
    let text = truncate(text, MAX_MESSAGE_LEN);
    if let Some(MaybeInaccessibleMessage::Regular(msg)) = &q.message {
        match bot
            .edit_message_text(msg.chat.id, msg.id, &text)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview())
            .reply_markup(kb.clone())
            .await
        {
            Ok(_) => return Ok(()),
            Err(RequestError::Api(ApiError::MessageNotModified)) => return Ok(()),
            Err(e) => warn!("Edit failed ({}), sending a new message", e),
        }
    }
    let chat = q
        .message
        .as_ref()
        .map(|m| m.chat().id)
        .unwrap_or(ChatId(q.from.id.0 as i64));
    send_html(bot, chat, &text, Some(kb)).await
}

/// Answer a callback query. Telegram accepts ONE answer per query (max 200 chars),
/// so errors after a toast must be shown with [`show_error`] instead.
async fn toast(bot: &Bot, q: &CallbackQuery, text: &str) {
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text(truncate(text, 190))
        .await;
}

/// Popup answer (only when the query was not answered yet).
async fn alert(bot: &Bot, q: &CallbackQuery, text: &str) {
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text(truncate(text, 190))
        .show_alert(true)
        .await;
}

/// Replace the message with an error and a retry button (for already-answered queries).
async fn show_error(bot: &Bot, q: &CallbackQuery, text: &str, retry: Option<String>) -> Result<()> {
    let mut row = Vec::new();
    if let Some(cb) = retry {
        row.push(btn("🔄 Спробувати ще", cb));
    }
    row.push(btn("🏠 Меню", "m"));
    show(
        bot,
        q,
        &format!("❌ {}", Html.esc(text)),
        InlineKeyboardMarkup::new(vec![row]),
    )
    .await
}

/// Short hash of a house number, stored in callbacks to detect list changes.
fn house_hash(house: &str) -> String {
    content_hash(house)[..4].to_string()
}

// ═══════════════════════════════════════════════════════════════════════════
// KEYBOARDS
// ═══════════════════════════════════════════════════════════════════════════

fn main_menu_kb() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            btn("📋 Графік за чергою", "gl:0"),
            btn("🏠 Пошук за адресою", "a"),
        ],
        vec![
            btn("⭐ Мої підписки", "my"),
            btn("⚙️ Редагувати підписки", "se"),
        ],
    ])
}

fn pages(total: usize, per_page: usize) -> usize {
    total.div_ceil(per_page).max(1)
}

fn page_nav(prefix: &str, page: usize, total_pages: usize) -> Option<Vec<InlineKeyboardButton>> {
    (total_pages > 1).then(|| {
        let prev = if page > 0 { page - 1 } else { total_pages - 1 };
        let next = (page + 1) % total_pages;
        vec![
            btn("◀️", format!("{}{}", prefix, prev)),
            btn(format!("{}/{}", page + 1, total_pages), "noop"),
            btn("▶️", format!("{}{}", prefix, next)),
        ]
    })
}

/// Grid of groups for viewing.
fn groups_kb(groups: &[String], page: usize) -> InlineKeyboardMarkup {
    let total = pages(groups.len(), GROUPS_PER_PAGE);
    let page = page.min(total - 1);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = groups
        .iter()
        .skip(page * GROUPS_PER_PAGE)
        .take(GROUPS_PER_PAGE)
        .collect::<Vec<_>>()
        .chunks(GROUPS_PER_ROW)
        .map(|chunk| {
            chunk
                .iter()
                .map(|g| btn(groups::short_label(g), format!("g:{}", g)))
                .collect()
        })
        .collect();
    if let Some(nav) = page_nav("gl:", page, total) {
        rows.push(nav);
    }
    rows.push(vec![
        btn("🏠 Пошук за адресою", "a"),
        btn("⚙️ Підписки", "se"),
    ]);
    InlineKeyboardMarkup::new(rows)
}

/// Grid of groups with subscription toggles.
fn toggle_kb(groups: &[String], subscribed: &[String], page: usize) -> InlineKeyboardMarkup {
    let total = pages(groups.len(), GROUPS_PER_PAGE);
    let page = page.min(total - 1);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = groups
        .iter()
        .skip(page * GROUPS_PER_PAGE)
        .take(GROUPS_PER_PAGE)
        .collect::<Vec<_>>()
        .chunks(GROUPS_PER_ROW)
        .map(|chunk| {
            chunk
                .iter()
                .map(|g| {
                    let label = groups::short_label(g);
                    let label = if subscribed.contains(g) {
                        format!("✅{}", label)
                    } else {
                        label
                    };
                    btn(label, format!("st:{}:{}", page, g))
                })
                .collect()
        })
        .collect();
    if let Some(nav) = page_nav("sl:", page, total) {
        rows.push(nav);
    }
    rows.push(vec![btn("◀️ До підписок", "se"), btn("✅ Готово", "m")]);
    InlineKeyboardMarkup::new(rows)
}

fn group_view_kb(group: &str, subscribed: bool) -> InlineKeyboardMarkup {
    let sub = if subscribed {
        btn("🔕 Відписатися", format!("gu:{}", group))
    } else {
        btn("🔔 Підписатися", format!("gs:{}", group))
    };
    InlineKeyboardMarkup::new(vec![
        vec![sub, btn("🔄 Оновити", format!("gr:{}", group))],
        vec![btn("◀️ Черги", "gl:0"), btn("🏠 Меню", "m")],
    ])
}

fn cancel_kb() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![btn("✖️ Скасувати", "cancel")]])
}

fn notification_kb(kind: &OutKind) -> InlineKeyboardMarkup {
    match kind {
        OutKind::Schedule { group } => InlineKeyboardMarkup::new(vec![vec![
            btn("📋 Графік", format!("g:{}", group)),
            btn("⚙️ Підписки", "se"),
        ]]),
        OutKind::Address { sub_id } => InlineKeyboardMarkup::new(vec![vec![
            btn("🏠 Деталі", format!("av:{}", sub_id)),
            btn("⚙️ Підписки", "se"),
        ]]),
        OutKind::StaleGroup { group } => InlineKeyboardMarkup::new(vec![
            vec![btn("🏠 Підписатися на адресу", "a")],
            vec![btn("📋 Обрати нову чергу", "sl:0")],
            vec![btn(
                format!("🗑 Видалити підписку на {}", groups::short_label(group)),
                format!("sdn:{}", group),
            )],
        ]),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// SCREENS
// ═══════════════════════════════════════════════════════════════════════════

const WELCOME: &str = "👋 <b>Привіт!</b>\n\nЯ показую графіки відключень світла ДТЕК Дніпровські електромережі та сповіщаю про зміни.\n\n<b>Що я вмію:</b>\n📋 /groups — графік за чергою\n🏠 /address — знайти свій будинок: черга, аварійні відключення, орієнтовний час відновлення\n⭐ /my — графіки за вашими підписками\n⚙️ /subs — редагувати підписки (черги та адреси)\nℹ️ /status — стан бота\n\n💡 Не знаєте свою чергу? Підпишіться на адресу — я сам визначу чергу будинку і повідомлю, якщо ДТЕК її змінить.\nМожна просто написати адресу: <i>Дніпро, Конотопська, 27</i>";

async fn groups_screen(app: &App) -> (String, InlineKeyboardMarkup, usize) {
    let s = app.data.schedules().await;
    let groups = app.sorted_groups().await;
    let text = if groups.is_empty() {
        "⏳ Дані ще завантажуються, спробуйте за хвилину.".to_string()
    } else {
        format!(
            "🔌 <b>Оберіть чергу</b> ({} черг)\n🕐 Графік ДТЕК від {}",
            groups.len(),
            Html.esc(&s.fact_update)
        )
    };
    (text, groups_kb(&groups, 0), groups.len())
}

async fn group_text(app: &App, group: &str) -> String {
    let s = app.data.schedules().await;
    let title = groups::display_name(group, &s.group_names);
    match s.schedules.get(group) {
        Some(data) => {
            let body =
                render::render_group_schedule(&Html, data, &title, &s.fact_update, &kyiv_today());
            match app.data.schedule_staleness(&Html).await {
                Some(note) => format!("{}\n\n{}", note, body),
                None => body,
            }
        }
        None => format!(
            "⚠️ <b>{}</b>\n\nДля цієї черги немає даних у поточних графіках ДТЕК. Ймовірно, черги більше не існує — перевірте свою адресу через /address.",
            Html.esc(&title)
        ),
    }
}

async fn subs_editor(app: &App, user_id: i64) -> Result<(String, InlineKeyboardMarkup)> {
    let user_groups = app.subs.user_groups(user_id).await?;
    let addresses = app.subs.user_addresses(user_id).await?;
    let s = app.data.schedules().await;

    let mut text = String::from("⚙️ <b>Ваші підписки</b>\n");
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    let mut stale = 0;

    if user_groups.is_empty() && addresses.is_empty() {
        text.push_str("\nПідписок поки немає. Додайте чергу або адресу — я повідомлю про зміни графіка та аварійні відключення.\n");
    }
    if !user_groups.is_empty() {
        text.push_str("\n<b>Черги:</b>\n");
        for g in &user_groups {
            let label = groups::short_label(g);
            if s.schedules.is_empty() || s.schedules.contains_key(g) {
                text.push_str(&format!("• {}\n", Html.esc(&label)));
            } else {
                stale += 1;
                text.push_str(&format!(
                    "• ⚠️ {} — немає в поточних графіках\n",
                    Html.esc(&label)
                ));
            }
        }
        for chunk in user_groups.chunks(3) {
            rows.push(
                chunk
                    .iter()
                    .map(|g| {
                        btn(
                            format!("❌ {}", groups::short_label(g)),
                            format!("sd:g:{}", g),
                        )
                    })
                    .collect(),
            );
        }
    }
    if !addresses.is_empty() {
        text.push_str("\n<b>Адреси:</b>\n");
        for a in &addresses {
            let snapshot = app.subs.address_snapshot(&a.key).await.ok().flatten();
            let groups_note = snapshot
                .map(|h| {
                    if h.groups.is_empty() {
                        String::new()
                    } else {
                        format!(" — черга {}", render::groups_label(&h.groups))
                    }
                })
                .unwrap_or_default();
            text.push_str(&format!(
                "• {}{}\n",
                Html.esc(&a.key.display()),
                Html.esc(&groups_note)
            ));
            let short = if a.key.street.is_empty() {
                format!("{}, {}", a.key.city, a.key.house)
            } else {
                format!("{}, {}", a.key.street, a.key.house)
            };
            rows.push(vec![
                btn(
                    format!("🏠 {}", truncate(&short, 28)),
                    format!("av:{}", a.id),
                ),
                btn("❌", format!("sd:a:{}", a.id)),
            ]);
        }
    }
    if stale > 0 {
        text.push_str("\n⚠️ Позначені черги зникли з графіків ДТЕК — їх варто видалити й підписатися на адресу.\n");
        rows.push(vec![btn("🧹 Видалити неактуальні черги", "sx")]);
    }
    text.push_str("\nНатисніть ❌, щоб видалити підписку.");
    rows.push(vec![btn("➕ Черга", "sl:0"), btn("➕ Адреса", "a")]);
    rows.push(vec![btn("🏠 Меню", "m")]);
    Ok((text, InlineKeyboardMarkup::new(rows)))
}

async fn toggle_screen(
    app: &App,
    user_id: i64,
    page: usize,
) -> Result<(String, InlineKeyboardMarkup)> {
    let groups = app.sorted_groups().await;
    let subscribed = app.subs.user_groups(user_id).await?;
    let text = if subscribed.is_empty() {
        "📬 <b>Підписка на черги</b>\nНатисніть на чергу, щоб підписатися:".to_string()
    } else {
        format!(
            "📬 <b>Підписка на черги</b>\nВаші черги: {}\nНатисніть, щоб змінити:",
            Html.esc(&render::groups_label(&subscribed))
        )
    };
    Ok((text, toggle_kb(&groups, &subscribed, page)))
}

/// Address card + schedule of the house's group.
async fn address_card(
    app: &App,
    key: &AddressKey,
    street: &StreetHouses,
    house_name: &str,
) -> String {
    let house = &street.houses[house_name];
    let cek = app.data.cek_text().await;
    let mut text =
        render::render_house(&Html, key, house, &street.update_timestamp, cek.as_deref());
    let now = chrono::Utc::now().timestamp();
    if let Some(note) = render::address_staleness_note(&Html, street.fetched_at, now) {
        text = format!("{}\n\n{}", note, text);
    }
    if let Some(note) = app.data.schedule_staleness(&Html).await {
        text.push_str(&format!("\n{}\n", note));
    }
    let s = app.data.schedules().await;
    let today = kyiv_today();
    for g in &house.groups {
        if let Some(data) = s.schedules.get(g) {
            text.push_str(&format!(
                "\n━━━━━━━━━━━━━━\n🏷 <b>{}</b> · графік ДТЕК від {}\n\n{}",
                Html.esc(&groups::display_name(g, &s.group_names)),
                Html.esc(&s.fact_update),
                render::render_days(&Html, data, &today, &Default::default())
            ));
        }
    }
    text
}

// ═══════════════════════════════════════════════════════════════════════════
// ADDRESS FLOW
// ═══════════════════════════════════════════════════════════════════════════

async fn city_choices(
    app: &App,
    query: &str,
) -> Option<(String, InlineKeyboardMarkup, Vec<usize>, Arc<StreetCatalog>)> {
    let cat = app.data.catalog().await?;
    let found = cat.search_cities(query, SEARCH_LIMIT);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = found
        .iter()
        .map(|&ci| {
            vec![btn(
                cat.cities[ci].clone(),
                format!("c:{}:{}", cat.tag(), ci),
            )]
        })
        .collect();
    rows.push(vec![btn("✖️ Скасувати", "cancel")]);
    let text = if found.is_empty() {
        format!(
            "🤷 Населений пункт «{}» не знайдено. Спробуйте написати інакше (українською, без «м.» / «с.»).",
            Html.esc(query)
        )
    } else {
        "🏙 Оберіть населений пункт:".to_string()
    };
    Some((text, InlineKeyboardMarkup::new(rows), found, cat))
}

fn street_prompt(cat: &StreetCatalog, ci: usize) -> String {
    format!(
        "📍 <b>{}</b>\n\nВведіть назву вулиці (можна частину, напр. «Конотоп»):",
        Html.esc(&cat.cities[ci])
    )
}

async fn street_choices(
    cat: &StreetCatalog,
    ci: usize,
    query: &str,
) -> (String, InlineKeyboardMarkup, Vec<usize>) {
    let found = cat.search_streets(ci, query, SEARCH_LIMIT);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = found
        .iter()
        .map(|&si| {
            vec![btn(
                truncate(&cat.streets[ci][si], 60),
                format!("s:{}:{}:{}", cat.tag(), ci, si),
            )]
        })
        .collect();
    rows.push(vec![
        btn("🔁 Інший населений пункт", "a"),
        btn("✖️ Скасувати", "cancel"),
    ]);
    let text = if found.is_empty() {
        format!(
            "🤷 Вулицю «{}» у {} не знайдено. Спробуйте частину назви або стару/нову назву.",
            Html.esc(query),
            Html.esc(&cat.cities[ci])
        )
    } else {
        format!("📍 <b>{}</b>\nОберіть вулицю:", Html.esc(&cat.cities[ci]))
    };
    (text, InlineKeyboardMarkup::new(rows), found)
}

fn houses_kb(
    cat: &StreetCatalog,
    ci: usize,
    si: usize,
    street: &StreetHouses,
    page: usize,
) -> InlineKeyboardMarkup {
    let houses = street.sorted_houses();
    let total = pages(houses.len(), HOUSES_PER_PAGE);
    let page = page.min(total - 1);
    let tag = cat.tag();
    let mut rows: Vec<Vec<InlineKeyboardButton>> = houses
        .iter()
        .enumerate()
        .skip(page * HOUSES_PER_PAGE)
        .take(HOUSES_PER_PAGE)
        .collect::<Vec<_>>()
        .chunks(HOUSES_PER_ROW)
        .map(|chunk| {
            chunk
                .iter()
                .map(|(hi, h)| {
                    btn(
                        truncate(h, 10),
                        format!("h:{}:{}:{}:{}:{}", tag, ci, si, hi, house_hash(h)),
                    )
                })
                .collect()
        })
        .collect();
    if let Some(nav) = page_nav(&format!("hp:{}:{}:{}:", tag, ci, si), page, total) {
        rows.push(nav);
    }
    let back = if cat.city_without_streets(ci) {
        btn("🔁 Інша адреса", "a")
    } else {
        btn("🔁 Інша вулиця", format!("c:{}:{}", tag, ci))
    };
    rows.push(vec![back, btn("✖️ Скасувати", "cancel")]);
    InlineKeyboardMarkup::new(rows)
}

fn street_of(cat: &StreetCatalog, ci: usize, si: usize) -> String {
    if cat.city_without_streets(ci) {
        String::new()
    } else {
        cat.street(ci, si).unwrap_or_default().to_string()
    }
}

/// Load houses of a street for the UI (with fallbacks and user-facing errors).
async fn load_street(
    app: &App,
    city: &str,
    street: &str,
    max_age: Duration,
) -> Result<StreetHouses, String> {
    match app
        .data
        .street_houses(city, street, max_age, STREET_WAIT)
        .await
    {
        Ok(sh) if sh.houses.is_empty() => {
            Err("ДТЕК не повернув жодного будинку для цієї вулиці.".into())
        }
        Ok(sh) => Ok(sh),
        Err(e) => {
            warn!("Street lookup failed for {}, {}: {}", city, street, e);
            Err(format!("Не вдалося отримати дані ДТЕК: {}", e))
        }
    }
}

fn houses_prompt(city: &str, street: &str, count: usize) -> String {
    let place = if street.is_empty() {
        city.to_string()
    } else {
        format!("{}, {}", city, street)
    };
    format!(
        "📍 <b>{}</b>\n\nОберіть будинок ({}) або напишіть номер:",
        Html.esc(&place),
        count
    )
}

async fn address_card_kb(
    app: &App,
    user_id: i64,
    key: &AddressKey,
    tag: &str,
    ci: usize,
    si: usize,
    hi: usize,
) -> InlineKeyboardMarkup {
    let existing = app.subs.find_address_sub(user_id, key).await.ok().flatten();
    let sub = match existing {
        Some(s) => btn("🔕 Відписатися від адреси", format!("au:{}", s.id)),
        None => btn(
            "🔔 Підписатися на адресу",
            format!("as:{}:{}:{}:{}:{}", tag, ci, si, hi, house_hash(&key.house)),
        ),
    };
    InlineKeyboardMarkup::new(vec![
        vec![sub],
        vec![
            btn(
                "🔄 Оновити",
                format!("hr:{}:{}:{}:{}:{}", tag, ci, si, hi, house_hash(&key.house)),
            ),
            btn(
                "◀️ Інший будинок",
                format!("hp:{}:{}:{}:{}", tag, ci, si, hi / HOUSES_PER_PAGE),
            ),
        ],
        vec![btn("⚙️ Підписки", "se"), btn("🏠 Меню", "m")],
    ])
}

/// Show the houses of a resolved street, or the card directly when `house_query` matches.
#[allow(clippy::too_many_arguments)]
async fn present_street(
    bot: &Bot,
    app: &App,
    chat: ChatId,
    user_id: i64,
    cat: &StreetCatalog,
    ci: usize,
    si: usize,
    house_query: Option<&str>,
) -> Result<()> {
    let city = cat.cities[ci].clone();
    let street = street_of(cat, ci, si);
    let _ = bot.send_chat_action(chat, ChatAction::Typing).await;
    let sh = match load_street(app, &city, &street, STREET_MAX_AGE).await {
        Ok(sh) => sh,
        Err(e) => {
            bot.send_message(chat, format!("❌ {}", e)).await?;
            return Ok(());
        }
    };
    app.set_dialog(
        chat.0,
        Await::House {
            tag: cat.tag().to_string(),
            ci,
            si,
        },
    )
    .await;

    if let Some(hq) = house_query
        && let Some(house) = sh.find_house(hq)
    {
        let hi = sh
            .sorted_houses()
            .iter()
            .position(|h| *h == house)
            .unwrap_or(0);
        let key = AddressKey::new(&city, &street, house);
        let text = address_card(app, &key, &sh, house).await;
        let kb = address_card_kb(app, user_id, &key, cat.tag(), ci, si, hi).await;
        return send_html(bot, chat, &text, Some(kb)).await;
    }
    send_html(
        bot,
        chat,
        &houses_prompt(&city, &street, sh.houses.len()),
        Some(houses_kb(cat, ci, si, &sh, 0)),
    )
    .await
}

/// Resolve "Дніпро, Конотопська, 27" typed in one message.
async fn one_shot_address(
    bot: &Bot,
    app: &App,
    chat: ChatId,
    user_id: i64,
    text: &str,
) -> Result<()> {
    let Some(cat) = app.data.catalog().await else {
        bot.send_message(
            chat,
            "⏳ Довідник адрес ще завантажується, спробуйте за хвилину.",
        )
        .await?;
        return Ok(());
    };
    let parts: Vec<&str> = text
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        app.set_dialog(chat.0, Await::City).await;
        return send_html(bot, chat, "Введіть населений пункт:", Some(cancel_kb())).await;
    }
    let Some(ci) = cat.best_city(parts[0]) else {
        let (t, kb, _, _) = city_choices(app, parts[0]).await.expect("catalog present");
        app.set_dialog(chat.0, Await::City).await;
        return send_html(bot, chat, &t, Some(kb)).await;
    };

    let (street_query, mut house_query) = match parts.len() {
        0 | 1 => (String::new(), None),
        2 => {
            // "Конотопська 27" -> street + house
            let p = parts[1];
            match p.rsplit_once(' ') {
                Some((s, h)) if h.chars().next().is_some_and(|c| c.is_ascii_digit()) => {
                    (s.to_string(), Some(h.to_string()))
                }
                _ => (p.to_string(), None),
            }
        }
        _ => (parts[1].to_string(), Some(parts[2..].join(" "))),
    };

    let si = if cat.city_without_streets(ci) {
        if house_query.is_none() && !street_query.is_empty() {
            house_query = Some(street_query.clone());
        }
        0
    } else if street_query.is_empty() {
        app.set_dialog(
            chat.0,
            Await::Street {
                tag: cat.tag().to_string(),
                ci,
            },
        )
        .await;
        return send_html(bot, chat, &street_prompt(&cat, ci), Some(cancel_kb())).await;
    } else {
        match cat.best_street(ci, &street_query) {
            Some(si) => si,
            None => {
                let (t, kb, _) = street_choices(&cat, ci, &street_query).await;
                app.set_dialog(
                    chat.0,
                    Await::Street {
                        tag: cat.tag().to_string(),
                        ci,
                    },
                )
                .await;
                return send_html(bot, chat, &t, Some(kb)).await;
            }
        }
    };

    present_street(
        bot,
        app,
        chat,
        user_id,
        &cat,
        ci,
        si,
        house_query.as_deref(),
    )
    .await
}

/// Free text while a dialog is active (or a fresh search in private chats).
async fn handle_text(bot: Bot, msg: Message, app: AppRef) -> Result<()> {
    let Some(text) = msg.text().map(|t| t.trim().to_string()) else {
        return Ok(());
    };
    if text.is_empty() || text.starts_with('/') {
        return Ok(());
    }
    let chat = msg.chat.id;
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(chat.0);

    match app.dialog(chat.0).await {
        Some(Await::City) => {
            if text.contains(',') {
                return one_shot_address(&bot, &app, chat, user_id, &text).await;
            }
            let Some((t, kb, found, cat)) = city_choices(&app, &text).await else {
                bot.send_message(
                    chat,
                    "⏳ Довідник адрес ще завантажується, спробуйте за хвилину.",
                )
                .await?;
                return Ok(());
            };
            let pick = cat
                .confident_city(&text)
                .or_else(|| (found.len() == 1).then(|| found[0]));
            if let Some(ci) = pick {
                if cat.city_without_streets(ci) {
                    return present_street(&bot, &app, chat, user_id, &cat, ci, 0, None).await;
                }
                app.set_dialog(
                    chat.0,
                    Await::Street {
                        tag: cat.tag().to_string(),
                        ci,
                    },
                )
                .await;
                return send_html(&bot, chat, &street_prompt(&cat, ci), Some(cancel_kb())).await;
            }
            send_html(&bot, chat, &t, Some(kb)).await
        }
        Some(Await::Street { tag, ci }) => {
            let Some(cat) = app.catalog_for(&tag).await else {
                app.set_dialog(chat.0, Await::City).await;
                return send_html(
                    &bot,
                    chat,
                    "🔄 Довідник адрес оновився. Введіть населений пункт ще раз:",
                    Some(cancel_kb()),
                )
                .await;
            };
            let (t, kb, found) = street_choices(&cat, ci, &text).await;
            let pick = cat
                .confident_street(ci, &text)
                .or_else(|| (found.len() == 1).then(|| found[0]));
            if let Some(si) = pick {
                return present_street(&bot, &app, chat, user_id, &cat, ci, si, None).await;
            }
            send_html(&bot, chat, &t, Some(kb)).await
        }
        Some(Await::House { tag, ci, si }) => {
            let Some(cat) = app.catalog_for(&tag).await else {
                app.set_dialog(chat.0, Await::City).await;
                return send_html(
                    &bot,
                    chat,
                    "🔄 Довідник адрес оновився. Введіть населений пункт ще раз:",
                    Some(cancel_kb()),
                )
                .await;
            };
            let city = cat.cities[ci].clone();
            let street = street_of(&cat, ci, si);
            let sh = match load_street(&app, &city, &street, STREET_MAX_AGE).await {
                Ok(sh) => sh,
                Err(e) => {
                    bot.send_message(chat, format!("❌ {}", e)).await?;
                    return Ok(());
                }
            };
            if let Some(house) = sh.find_house(&text) {
                let hi = sh
                    .sorted_houses()
                    .iter()
                    .position(|h| *h == house)
                    .unwrap_or(0);
                let key = AddressKey::new(&city, &street, house);
                let card = address_card(&app, &key, &sh, house).await;
                let kb = address_card_kb(&app, user_id, &key, &tag, ci, si, hi).await;
                return send_html(&bot, chat, &card, Some(kb)).await;
            }
            let sorted = sh.sorted_houses();
            let suggestions = sh.suggest_houses(&text, 12);
            let mut rows: Vec<Vec<InlineKeyboardButton>> = suggestions
                .chunks(HOUSES_PER_ROW)
                .map(|chunk| {
                    chunk
                        .iter()
                        .map(|h| {
                            let hi = sorted.iter().position(|x| x == h).unwrap_or(0);
                            btn(
                                truncate(h, 10),
                                format!("h:{}:{}:{}:{}:{}", tag, ci, si, hi, house_hash(h)),
                            )
                        })
                        .collect()
                })
                .collect();
            rows.push(vec![
                btn("📋 Усі будинки", format!("hp:{}:{}:{}:0", tag, ci, si)),
                btn("✖️ Скасувати", "cancel"),
            ]);
            let t = if suggestions.is_empty() {
                format!(
                    "🤷 Будинку «{}» немає у списку ДТЕК для цієї вулиці.",
                    Html.esc(&text)
                )
            } else {
                format!(
                    "🤷 Точного збігу для «{}» немає. Можливо, ви мали на увазі:",
                    Html.esc(&text)
                )
            };
            send_html(&bot, chat, &t, Some(InlineKeyboardMarkup::new(rows))).await
        }
        None => {
            if !msg.chat.is_private() {
                return Ok(());
            }
            // A group number like "3.2"?
            if let Some(g) = groups::normalize_group_input(&text)
                && text.len() <= 16
            {
                let subscribed = app.subs.user_groups(user_id).await?.contains(&g);
                let body = group_text(&app, &g).await;
                return send_html(&bot, chat, &body, Some(group_view_kb(&g, subscribed))).await;
            }
            if text.contains(',') {
                return one_shot_address(&bot, &app, chat, user_id, &text).await;
            }
            app.set_dialog(chat.0, Await::City).await;
            match city_choices(&app, &text).await {
                Some((_, _, found, cat))
                    if found.len() == 1 || cat.confident_city(&text).is_some() =>
                {
                    let ci = cat.confident_city(&text).unwrap_or(found[0]);
                    if cat.city_without_streets(ci) {
                        return present_street(&bot, &app, chat, user_id, &cat, ci, 0, None).await;
                    }
                    app.set_dialog(
                        chat.0,
                        Await::Street {
                            tag: cat.tag().to_string(),
                            ci,
                        },
                    )
                    .await;
                    send_html(&bot, chat, &street_prompt(&cat, ci), Some(cancel_kb())).await
                }
                Some((_, _, found, _)) if found.is_empty() => {
                    app.clear_dialog(chat.0).await;
                    send_html(
                        &bot,
                        chat,
                        "🤔 Не зрозумів. Напишіть адресу (напр. <i>Дніпро, Конотопська, 27</i>), номер черги (напр. <i>14.1</i>) або оберіть дію:",
                        Some(main_menu_kb()),
                    )
                    .await
                }
                Some((t, kb, _, _)) => send_html(&bot, chat, &t, Some(kb)).await,
                None => {
                    bot.send_message(
                        chat,
                        "⏳ Довідник адрес ще завантажується, спробуйте за хвилину.",
                    )
                    .await?;
                    Ok(())
                }
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// COMMANDS
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Clone, BotCommands)]
#[command(rename_rule = "lowercase")]
enum Command {
    #[command(description = "Головне меню")]
    Start,
    #[command(description = "Довідка", hide)]
    Help,
    #[command(description = "Графік за чергою")]
    Groups,
    #[command(description = "Пошук за адресою (можна одразу: /address Дніпро, Конотопська, 27)")]
    Address(String),
    #[command(description = "Графіки за моїми підписками")]
    My,
    #[command(description = "Редагувати підписки")]
    Subs,
    #[command(description = "Підписка на черги", hide)]
    Subscribe,
    #[command(description = "Стан бота")]
    Status,
    #[command(description = "Скасувати пошук", hide)]
    Cancel,
}

async fn send_my(bot: &Bot, app: &App, chat: ChatId, user_id: i64) -> Result<()> {
    let user_groups = app.subs.user_groups(user_id).await?;
    let addresses = app.subs.user_addresses(user_id).await?;
    if user_groups.is_empty() && addresses.is_empty() {
        return send_html(
            bot,
            chat,
            "📭 У вас немає підписок.\nДодайте чергу або адресу:",
            Some(InlineKeyboardMarkup::new(vec![vec![
                btn("➕ Черга", "sl:0"),
                btn("➕ Адреса", "a"),
            ]])),
        )
        .await;
    }
    let _ = bot.send_chat_action(chat, ChatAction::Typing).await;
    for g in &user_groups {
        let subscribed = true;
        send_html(
            bot,
            chat,
            &group_text(app, g).await,
            Some(group_view_kb(g, subscribed)),
        )
        .await?;
    }
    for a in &addresses {
        match load_street(app, &a.key.city, &a.key.street, STREET_MAX_AGE).await {
            Ok(sh) => match sh.find_house(&a.key.house) {
                Some(house) => {
                    let card = address_card(app, &a.key, &sh, house).await;
                    let kb = InlineKeyboardMarkup::new(vec![vec![
                        btn("🔄 Оновити", format!("av:{}", a.id)),
                        btn("🔕 Відписатися", format!("au:{}", a.id)),
                    ]]);
                    send_html(bot, chat, &card, Some(kb)).await?;
                }
                None => {
                    let t = format!(
                        "⚠️ <b>{}</b>\nБудинку більше немає у списку ДТЕК. Видаліть підписку в /subs і знайдіть адресу заново.",
                        Html.esc(&a.key.display())
                    );
                    send_html(bot, chat, &t, None).await?;
                }
            },
            Err(e) => {
                let t = format!("⚠️ <b>{}</b>\n{}", Html.esc(&a.key.display()), Html.esc(&e));
                send_html(bot, chat, &t, None).await?;
            }
        }
    }
    Ok(())
}

async fn status_text(app: &App) -> Result<String> {
    let st = app.data.status().await;
    let (users, group_subs, addr_subs) = app.subs.counts().await?;
    let now = chrono::Utc::now().timestamp();
    let checked = if st.checked_at > 0 {
        let at = chrono::DateTime::from_timestamp(st.checked_at, 0).unwrap_or_default();
        format!(
            "{} ({} хв тому)",
            kyiv_format(at, "%H:%M %d.%m"),
            (now - st.checked_at) / 60
        )
    } else {
        "ще не перевірявся".to_string()
    };
    let producer = match (&st.producer.holder, st.producer.heartbeat_at) {
        (Some(h), Some(t)) => format!("{} (активність {} с тому)", h, now - t),
        _ => "немає даних".to_string(),
    };
    let mut text = format!(
        "📊 <b>Стан бота</b>\n\n<b>Дані ДТЕК</b>\n• Джерело: {}\n• Графік ДТЕК від: {}\n• Остання перевірка: {}\n• Черг у графіку: {}\n• Населених пунктів у довіднику: {}\n• Опитувач сайту: {}\n• Маршрут до сайту: {}\n\n<b>Підписки</b>\n• Користувачів: {}\n• На черги: {}\n• На адреси: {}",
        Html.esc(st.mode.describe()),
        Html.esc(&st.fact_update),
        Html.esc(&checked),
        st.groups,
        st.catalog_size,
        Html.esc(&producer),
        Html.esc(st.site_route.as_deref().unwrap_or("—")),
        users,
        group_subs,
        addr_subs
    );
    if let Some(at) = st.site_retry_at {
        let at = chrono::DateTime::from_timestamp(at, 0).unwrap_or_default();
        text.push_str(&format!(
            "\n\n⏸ Сайт ДТЕК недоступний, запити призупинено до {}",
            kyiv_format(at, "%H:%M")
        ));
    }
    if let Some((err, at)) = &st.producer.last_error
        && now - at < 3600
    {
        text.push_str(&format!(
            "\n\n⚠️ Остання помилка ({} хв тому): {}",
            (now - at) / 60,
            Html.esc(&truncate(err, 200))
        ));
    }
    Ok(text)
}

async fn command_handler(bot: Bot, msg: Message, cmd: Command, app: AppRef) -> Result<()> {
    let chat = msg.chat.id;
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(chat.0);
    match cmd {
        Command::Start | Command::Help => {
            app.clear_dialog(chat.0).await;
            send_html(&bot, chat, WELCOME, Some(main_menu_kb())).await
        }
        Command::Groups => {
            app.data.wait_for_schedules(Duration::from_secs(20)).await;
            let (text, kb, _) = groups_screen(&app).await;
            send_html(&bot, chat, &text, Some(kb)).await
        }
        Command::Address(query) => {
            if query.trim().is_empty() {
                app.set_dialog(chat.0, Await::City).await;
                send_html(
                    &bot,
                    chat,
                    "🏠 <b>Пошук за адресою</b>\n\nВведіть населений пункт (напр. «Дніпро») або одразу повну адресу через кому: <i>Дніпро, Конотопська, 27</i>",
                    Some(cancel_kb()),
                )
                .await
            } else if query.contains(',') {
                one_shot_address(&bot, &app, chat, user_id, query.trim()).await
            } else {
                app.set_dialog(chat.0, Await::City).await;
                match city_choices(&app, query.trim()).await {
                    Some((t, kb, _, _)) => send_html(&bot, chat, &t, Some(kb)).await,
                    None => {
                        bot.send_message(
                            chat,
                            "⏳ Довідник адрес ще завантажується, спробуйте за хвилину.",
                        )
                        .await?;
                        Ok(())
                    }
                }
            }
        }
        Command::My => send_my(&bot, &app, chat, user_id).await,
        Command::Subs => {
            let (text, kb) = subs_editor(&app, user_id).await?;
            send_html(&bot, chat, &text, Some(kb)).await
        }
        Command::Subscribe => {
            app.data.wait_for_schedules(Duration::from_secs(20)).await;
            let (text, kb) = toggle_screen(&app, user_id, 0).await?;
            send_html(&bot, chat, &text, Some(kb)).await
        }
        Command::Status => send_html(&bot, chat, &status_text(&app).await?, None).await,
        Command::Cancel => {
            app.clear_dialog(chat.0).await;
            send_html(&bot, chat, "✖️ Скасовано.", Some(main_menu_kb())).await
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// CALLBACKS
// ═══════════════════════════════════════════════════════════════════════════

fn parse_idx(s: Option<&&str>) -> Option<usize> {
    s.and_then(|v| v.parse().ok())
}

/// Resolve `tag:ci:si:hi:hash` callback parts into catalog + street data + house + index.
async fn resolve_house(
    app: &App,
    parts: &[&str],
    max_age: Duration,
) -> Result<
    (
        Arc<StreetCatalog>,
        usize,
        usize,
        StreetHouses,
        String,
        usize,
    ),
    String,
> {
    let (Some(tag), Some(ci), Some(si), Some(hi)) = (
        parts.get(1),
        parse_idx(parts.get(2)),
        parse_idx(parts.get(3)),
        parse_idx(parts.get(4)),
    ) else {
        return Err("Некоректна кнопка".into());
    };
    let cat = app
        .catalog_for(tag)
        .await
        .ok_or_else(|| "Довідник адрес оновився — почніть пошук заново (/address)".to_string())?;
    let city = cat.city(ci).ok_or("Застаріла кнопка")?.to_string();
    let street = street_of(&cat, ci, si);
    let sh = load_street(app, &city, &street, max_age).await?;
    let sorted = sh.sorted_houses();
    let expected = parts.get(5).copied();
    let matches = |h: &str| expected.is_none_or(|x| house_hash(h) == x);
    // The list may have changed since the button was drawn: verify by hash, then search.
    let (hi, house) = match sorted.get(hi) {
        Some(h) if matches(h) => (hi, h.to_string()),
        _ => sorted
            .iter()
            .position(|h| expected.is_some() && matches(h))
            .map(|i| (i, sorted[i].to_string()))
            .ok_or_else(|| "Список будинків змінився — оберіть будинок ще раз".to_string())?,
    };
    Ok((cat, ci, si, sh, house, hi))
}

async fn callback_handler(bot: Bot, q: CallbackQuery, app: AppRef) -> Result<()> {
    let data = q.data.clone().unwrap_or_default();
    let user_id = q.from.id.0 as i64;
    let chat_id = q
        .message
        .as_ref()
        .map(|m| m.chat().id)
        .unwrap_or(ChatId(user_id));
    info!("Callback {} from {}", data, user_id);
    let parts: Vec<&str> = data.split(':').collect();
    let action = parts.first().copied().unwrap_or("");
    let rest = data.split_once(':').map(|(_, r)| r).unwrap_or("");

    match action {
        "noop" => toast(&bot, &q, "").await,
        "m" => {
            toast(&bot, &q, "").await;
            app.clear_dialog(chat_id.0).await;
            show(&bot, &q, WELCOME, main_menu_kb()).await?;
        }
        "cancel" => {
            toast(&bot, &q, "Скасовано").await;
            app.clear_dialog(chat_id.0).await;
            show(&bot, &q, "✖️ Пошук скасовано.", main_menu_kb()).await?;
        }
        "gl" => {
            toast(&bot, &q, "").await;
            let groups = app.sorted_groups().await;
            let (text, _, _) = groups_screen(&app).await;
            show(
                &bot,
                &q,
                &text,
                groups_kb(&groups, rest.parse().unwrap_or(0)),
            )
            .await?;
        }
        "g" => {
            toast(&bot, &q, "").await;
            let subscribed = app
                .subs
                .user_groups(user_id)
                .await?
                .contains(&rest.to_string());
            show(
                &bot,
                &q,
                &group_text(&app, rest).await,
                group_view_kb(rest, subscribed),
            )
            .await?;
        }
        "gs" | "gu" => {
            let title = app.group_title(rest).await;
            if action == "gs" {
                app.subs.subscribe_group(user_id, chat_id.0, rest).await?;
                toast(&bot, &q, &format!("✅ Підписано: {}", title)).await;
            } else {
                app.subs.unsubscribe_group(user_id, rest).await?;
                toast(&bot, &q, &format!("🔕 Відписано: {}", title)).await;
            }
            if let Some(MaybeInaccessibleMessage::Regular(msg)) = &q.message {
                let _ = bot
                    .edit_message_reply_markup(msg.chat.id, msg.id)
                    .reply_markup(group_view_kb(rest, action == "gs"))
                    .await;
            }
        }
        "gr" => {
            let paused = app.data.site_retry_at().await.is_some();
            toast(
                &bot,
                &q,
                if paused {
                    "⚠️ Сайт ДТЕК зараз недоступний — показую збережені дані"
                } else {
                    "🔄 Перевіряю оновлення…"
                },
            )
            .await;
            let before = app.data.schedules().await.checked_at;
            app.data.request_refresh().await?;
            // While the site is paused the producer makes no request: don't make the user wait.
            let wait = if paused {
                Duration::ZERO
            } else {
                Duration::from_secs(20)
            };
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = app.data.reload().await;
                if app.data.schedules().await.checked_at > before {
                    break;
                }
            }
            let subscribed = app
                .subs
                .user_groups(user_id)
                .await?
                .contains(&rest.to_string());
            show(
                &bot,
                &q,
                &group_text(&app, rest).await,
                group_view_kb(rest, subscribed),
            )
            .await?;
        }
        "sl" => {
            toast(&bot, &q, "").await;
            let (text, kb) = toggle_screen(&app, user_id, rest.parse().unwrap_or(0)).await?;
            show(&bot, &q, &text, kb).await?;
        }
        "st" => {
            let page: usize = parse_idx(parts.get(1)).unwrap_or(0);
            let group = parts.get(2..).map(|p| p.join(":")).unwrap_or_default();
            let subscribed = app.subs.user_groups(user_id).await?;
            let title = app.group_title(&group).await;
            if subscribed.contains(&group) {
                app.subs.unsubscribe_group(user_id, &group).await?;
                toast(&bot, &q, &format!("🔕 Відписано: {}", title)).await;
            } else {
                app.subs.subscribe_group(user_id, chat_id.0, &group).await?;
                toast(&bot, &q, &format!("✅ Підписано: {}", title)).await;
            }
            let (text, kb) = toggle_screen(&app, user_id, page).await?;
            show(&bot, &q, &text, kb).await?;
        }
        "se" => {
            toast(&bot, &q, "").await;
            let (text, kb) = subs_editor(&app, user_id).await?;
            show(&bot, &q, &text, kb).await?;
        }
        "sd" => {
            match (parts.get(1).copied(), parts.get(2..).map(|p| p.join(":"))) {
                (Some("g"), Some(group)) => {
                    app.subs.unsubscribe_group(user_id, &group).await?;
                    toast(
                        &bot,
                        &q,
                        &format!("🗑 Видалено: {}", groups::short_label(&group)),
                    )
                    .await;
                }
                (Some("a"), Some(id)) => {
                    let removed = app
                        .subs
                        .unsubscribe_address(user_id, id.parse().unwrap_or(-1))
                        .await?;
                    toast(
                        &bot,
                        &q,
                        if removed {
                            "🗑 Адресу видалено"
                        } else {
                            "Вже видалено"
                        },
                    )
                    .await;
                    let _ = app.notifier.sync_watch_list().await;
                }
                _ => toast(&bot, &q, "Некоректна кнопка").await,
            }
            let (text, kb) = subs_editor(&app, user_id).await?;
            show(&bot, &q, &text, kb).await?;
        }
        "sdn" => {
            // delete from the "group vanished" notice, keep the notice text
            app.subs.unsubscribe_group(user_id, rest).await?;
            toast(
                &bot,
                &q,
                &format!("🗑 Підписку на {} видалено", groups::short_label(rest)),
            )
            .await;
            if let Some(MaybeInaccessibleMessage::Regular(msg)) = &q.message {
                let _ = bot
                    .edit_message_reply_markup(msg.chat.id, msg.id)
                    .reply_markup(InlineKeyboardMarkup::new(vec![
                        vec![btn("🏠 Підписатися на адресу", "a")],
                        vec![btn("📋 Обрати нову чергу", "sl:0")],
                    ]))
                    .await;
            }
        }
        "sx" => {
            let current = app.data.schedules().await;
            let mut removed = 0;
            if !current.schedules.is_empty() {
                for g in app.subs.user_groups(user_id).await? {
                    if !current.schedules.contains_key(&g)
                        && app.subs.unsubscribe_group(user_id, &g).await?
                    {
                        removed += 1;
                    }
                }
            }
            toast(
                &bot,
                &q,
                &format!("🧹 Видалено неактуальних черг: {}", removed),
            )
            .await;
            let (text, kb) = subs_editor(&app, user_id).await?;
            show(&bot, &q, &text, kb).await?;
        }
        "my" => {
            toast(&bot, &q, "").await;
            send_my(&bot, &app, chat_id, user_id).await?;
        }
        "a" => {
            toast(&bot, &q, "").await;
            app.set_dialog(chat_id.0, Await::City).await;
            show(
                &bot,
                &q,
                "🏠 <b>Пошук за адресою</b>\n\nВведіть населений пункт (напр. «Дніпро») або одразу повну адресу через кому: <i>Дніпро, Конотопська, 27</i>",
                cancel_kb(),
            )
            .await?;
        }
        "c" => {
            let (Some(tag), Some(ci)) = (parts.get(1), parse_idx(parts.get(2))) else {
                {
                    toast(&bot, &q, "Некоректна кнопка").await;
                    return Ok(());
                }
            };
            let Some(cat) = app.catalog_for(tag).await else {
                {
                    alert(&bot, &q, "Довідник адрес оновився — почніть пошук заново").await;
                    return Ok(());
                }
            };
            if cat.city(ci).is_none() {
                {
                    toast(&bot, &q, "Застаріла кнопка").await;
                    return Ok(());
                }
            }
            if cat.city_without_streets(ci) {
                toast(&bot, &q, "⏳ Завантажую будинки…").await;
                let city = cat.cities[ci].clone();
                match load_street(&app, &city, "", STREET_MAX_AGE).await {
                    Ok(sh) => {
                        app.set_dialog(
                            chat_id.0,
                            Await::House {
                                tag: tag.to_string(),
                                ci,
                                si: 0,
                            },
                        )
                        .await;
                        show(
                            &bot,
                            &q,
                            &houses_prompt(&city, "", sh.houses.len()),
                            houses_kb(&cat, ci, 0, &sh, 0),
                        )
                        .await?;
                    }
                    Err(e) => show_error(&bot, &q, &e, Some(data.clone())).await?,
                }
            } else {
                toast(&bot, &q, "").await;
                app.set_dialog(
                    chat_id.0,
                    Await::Street {
                        tag: tag.to_string(),
                        ci,
                    },
                )
                .await;
                show(&bot, &q, &street_prompt(&cat, ci), cancel_kb()).await?;
            }
        }
        "s" | "hp" => {
            let (Some(tag), Some(ci), Some(si)) = (
                parts.get(1),
                parse_idx(parts.get(2)),
                parse_idx(parts.get(3)),
            ) else {
                {
                    toast(&bot, &q, "Некоректна кнопка").await;
                    return Ok(());
                }
            };
            let page = parse_idx(parts.get(4)).unwrap_or(0);
            let Some(cat) = app.catalog_for(tag).await else {
                {
                    alert(&bot, &q, "Довідник адрес оновився — почніть пошук заново").await;
                    return Ok(());
                }
            };
            let Some(city) = cat.city(ci).map(|c| c.to_string()) else {
                {
                    toast(&bot, &q, "Застаріла кнопка").await;
                    return Ok(());
                }
            };
            let street = street_of(&cat, ci, si);
            toast(&bot, &q, "⏳ Завантажую будинки…").await;
            if action == "s" {
                show(
                    &bot,
                    &q,
                    &format!("⏳ Завантажую список будинків: {}…", Html.esc(&street)),
                    cancel_kb(),
                )
                .await?;
            }
            match load_street(&app, &city, &street, STREET_MAX_AGE).await {
                Ok(sh) => {
                    app.set_dialog(
                        chat_id.0,
                        Await::House {
                            tag: tag.to_string(),
                            ci,
                            si,
                        },
                    )
                    .await;
                    show(
                        &bot,
                        &q,
                        &houses_prompt(&city, &street, sh.houses.len()),
                        houses_kb(&cat, ci, si, &sh, page),
                    )
                    .await?;
                }
                Err(e) => {
                    show(
                        &bot,
                        &q,
                        &format!("❌ {}", Html.esc(&e)),
                        InlineKeyboardMarkup::new(vec![vec![
                            btn("🔄 Спробувати ще", format!("s:{}:{}:{}", tag, ci, si)),
                            btn("✖️ Скасувати", "cancel"),
                        ]]),
                    )
                    .await?;
                }
            }
        }
        "h" | "hr" => {
            let max_age = if action == "hr" {
                Duration::from_secs(60)
            } else {
                STREET_MAX_AGE
            };
            toast(
                &bot,
                &q,
                if action == "hr" {
                    "🔄 Оновлюю…"
                } else {
                    ""
                },
            )
            .await;
            match resolve_house(&app, &parts, max_age).await {
                Ok((cat, ci, si, sh, house, hi)) => {
                    let key = AddressKey::new(&sh.city, &sh.street, &house);
                    let card = address_card(&app, &key, &sh, &house).await;
                    let kb = address_card_kb(&app, user_id, &key, cat.tag(), ci, si, hi).await;
                    show(&bot, &q, &card, kb).await?;
                }
                Err(e) => show_error(&bot, &q, &e, Some(data.clone())).await?,
            }
        }
        "as" => match resolve_house(&app, &parts, Duration::from_secs(24 * 3600)).await {
            Ok((cat, ci, si, sh, house, hi)) => {
                let key = AddressKey::new(&sh.city, &sh.street, &house);
                match app.subs.subscribe_address(user_id, chat_id.0, &key).await? {
                    AddAddress::Added(_) | AddAddress::AlreadyExists(_) => {
                        if app.subs.address_snapshot(&key).await?.is_none() {
                            app.subs
                                .save_address_snapshot(&key, &sh.houses[&house])
                                .await?;
                        }
                        let _ = app.notifier.sync_watch_list().await;
                        toast(&bot, &q, "✅ Підписано на адресу").await;
                    }
                    AddAddress::LimitReached => {
                        alert(&bot, &q, "Досягнуто ліміт адрес. Видаліть зайві в /subs.").await;
                        return Ok(());
                    }
                }
                if let Some(MaybeInaccessibleMessage::Regular(msg)) = &q.message {
                    let kb = address_card_kb(&app, user_id, &key, cat.tag(), ci, si, hi).await;
                    let _ = bot
                        .edit_message_reply_markup(msg.chat.id, msg.id)
                        .reply_markup(kb)
                        .await;
                }
            }
            Err(e) => alert(&bot, &q, &e).await,
        },
        "au" => {
            let id: i64 = rest.parse().unwrap_or(-1);
            let removed = app.subs.unsubscribe_address(user_id, id).await?;
            let _ = app.notifier.sync_watch_list().await;
            toast(
                &bot,
                &q,
                if removed {
                    "🔕 Відписано від адреси"
                } else {
                    "Підписки вже немає"
                },
            )
            .await;
            if let Some(MaybeInaccessibleMessage::Regular(msg)) = &q.message {
                let _ = bot
                    .edit_message_reply_markup(msg.chat.id, msg.id)
                    .reply_markup(InlineKeyboardMarkup::new(vec![vec![
                        btn("⚙️ Підписки", "se"),
                        btn("🏠 Меню", "m"),
                    ]]))
                    .await;
            }
        }
        "av" => {
            let id: i64 = rest.parse().unwrap_or(-1);
            let Some(sub) = app
                .subs
                .address_sub(id)
                .await?
                .filter(|s| s.user_id == user_id)
            else {
                {
                    alert(&bot, &q, "Підписку не знайдено").await;
                    return Ok(());
                }
            };
            toast(&bot, &q, "⏳").await;
            match load_street(&app, &sub.key.city, &sub.key.street, STREET_MAX_AGE).await {
                Ok(sh) => match sh.find_house(&sub.key.house) {
                    Some(house) => {
                        let card = address_card(&app, &sub.key, &sh, house).await;
                        let kb = InlineKeyboardMarkup::new(vec![
                            vec![btn("🔄 Оновити", format!("av:{}", id)), btn("🔕 Відписатися", format!("au:{}", id))],
                            vec![btn("⚙️ Підписки", "se"), btn("🏠 Меню", "m")],
                        ]);
                        show(&bot, &q, &card, kb).await?;
                    }
                    None => {
                        show_error(&bot, &q, "Будинку більше немає у списку ДТЕК. Видаліть підписку та знайдіть адресу заново.", None)
                            .await?
                    }
                },
                Err(e) => show_error(&bot, &q, &e, Some(data.clone())).await?,
            }
        }
        _ => {
            warn!("Unknown callback: {}", data);
            toast(&bot, &q, "Кнопка застаріла").await;
        }
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// NOTIFICATIONS
// ═══════════════════════════════════════════════════════════════════════════

fn is_gone(e: &RequestError) -> bool {
    matches!(
        e,
        RequestError::Api(
            ApiError::BotBlocked
                | ApiError::UserDeactivated
                | ApiError::ChatNotFound
                | ApiError::BotKicked
                | ApiError::BotKickedFromSupergroup
                | ApiError::BotKickedFromChannel
        )
    )
}

/// Send a notification. Returns false only for transient failures (worth retrying).
async fn deliver(bot: &Bot, app: &App, o: &Outgoing) -> bool {
    for attempt in 0..2 {
        let result = bot
            .send_message(ChatId(o.chat_id), &o.text)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview())
            .reply_markup(notification_kb(&o.kind))
            .await;
        match result {
            Ok(_) => return true,
            Err(RequestError::RetryAfter(secs)) if attempt == 0 => {
                tokio::time::sleep(secs.duration()).await;
            }
            Err(e) if is_gone(&e) => {
                let removed = app.subs.remove_chat(o.chat_id).await.unwrap_or(0);
                warn!(
                    "Chat {} unreachable ({}), removed {} subscriptions",
                    o.chat_id, e, removed
                );
                return true;
            }
            Err(
                e @ (RequestError::Network(_) | RequestError::Io(_) | RequestError::RetryAfter(_)),
            ) => {
                warn!("Transient error notifying chat {}: {}", o.chat_id, e);
                return false;
            }
            Err(e) => {
                error!("Failed to notify chat {}: {}", o.chat_id, e);
                return true;
            }
        }
    }
    false
}

async fn notifier_loop(bot: Bot, app: AppRef) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        match app.notifier.tick(&Html).await {
            Ok(messages) => {
                if !messages.is_empty() {
                    info!("Delivering {} notifications", messages.len());
                }
                for o in &messages {
                    if deliver(&bot, &app, o).await
                        && let Err(e) = app.notifier.confirm(o).await
                    {
                        error!("Failed to record delivery: {}", e);
                    }
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
            }
            Err(e) => error!("Notifier tick failed: {}", e),
        }
        tokio::time::sleep(NOTIFY_INTERVAL).await;
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// MAIN
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::main]
async fn main() -> Result<()> {
    dtek_parse::init_logging("info,dtek_telegram_bot=info,dtek_parse=info,sqlx=warn");
    info!("Starting DTEK Telegram Bot v{}", env!("CARGO_PKG_VERSION"));

    let token = std::env::var("TELOXIDE_TOKEN").expect("TELOXIDE_TOKEN not set");
    let database_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:dtek_bot.db?mode=rwc".to_string());

    let db = connect_sqlite(&database_url, 5).await?;
    let subs = SubscriptionDb::open(db).await?;
    let data = DataClient::start(DataConfig::from_env(&database_url, "telegram-bot")?).await?;
    let notifier = Notifier::new(data.clone(), subs.clone(), CONSUMER);
    let app = Arc::new(App {
        data,
        subs,
        notifier,
        dialogs: Mutex::new(HashMap::new()),
    });

    let bot = Bot::new(token);
    if let Err(e) = bot.set_my_commands(Command::bot_commands()).await {
        warn!("Failed to set bot commands: {}", e);
    }

    tokio::spawn(notifier_loop(bot.clone(), app.clone()));

    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .branch(
                    dptree::entry()
                        .filter_command::<Command>()
                        .endpoint(command_handler),
                )
                .branch(dptree::endpoint(handle_text)),
        )
        .branch(Update::filter_callback_query().endpoint(callback_handler));

    info!("Bot is running");
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![app])
        .default_handler(|_| async {})
        .error_handler(LoggingErrorHandler::with_custom_text("Handler error"))
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
    Ok(())
}
