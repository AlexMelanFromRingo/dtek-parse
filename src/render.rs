//! Message rendering shared by the Telegram (HTML) and Discord (Markdown) bots.

use crate::address::{AddressKey, HouseChange, HouseInfo};
use crate::groups;
use crate::model::{DayChange, DaySchedule, ScheduleData};
use std::collections::BTreeMap;

/// Output markup flavour.
pub trait Markup: Send + Sync + 'static {
    /// Escape user/site provided text.
    fn esc(&self, s: &str) -> String;
    /// Bold, `s` is raw text (escaped inside).
    fn bold(&self, s: &str) -> String;
    /// Italic, `s` is raw text (escaped inside).
    fn italic(&self, s: &str) -> String;
}

/// Telegram HTML parse mode.
pub struct Html;

impl Markup for Html {
    fn esc(&self, s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    fn bold(&self, s: &str) -> String {
        format!("<b>{}</b>", self.esc(s))
    }
    fn italic(&self, s: &str) -> String {
        format!("<i>{}</i>", self.esc(s))
    }
}

/// Discord Markdown.
pub struct DiscordMd;

impl Markup for DiscordMd {
    fn esc(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if matches!(c, '*' | '_' | '~' | '`' | '|' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
    fn bold(&self, s: &str) -> String {
        format!("**{}**", self.esc(s))
    }
    fn italic(&self, s: &str) -> String {
        format!("*{}*", self.esc(s))
    }
}

/// Plain text (CLI, logs).
pub struct Plain;

impl Markup for Plain {
    fn esc(&self, s: &str) -> String {
        s.to_string()
    }
    fn bold(&self, s: &str) -> String {
        s.to_string()
    }
    fn italic(&self, s: &str) -> String {
        s.to_string()
    }
}

/// One day block.
pub fn render_day<M: Markup>(m: &M, day: &DaySchedule, mark: Option<DayChange>) -> String {
    let suffix = match mark {
        Some(DayChange::New) => " 🆕",
        Some(DayChange::Changed) => " ✏️ змінено",
        None => "",
    };
    let mut out = format!("📅 {}{}\n", m.bold(&day.header()), suffix);
    let light = day.light_ranges();
    let off = day.outage_ranges();
    let maybe = day.maybe_ranges();
    if !off.is_empty() {
        out.push_str(&format!(
            "❌ Без світла: {} ({})\n",
            m.esc(&off.join(", ")),
            DaySchedule::format_duration(day.outage_minutes())
        ));
    }
    if !maybe.is_empty() {
        out.push_str(&format!("⚠️ Можливо: {}\n", m.esc(&maybe.join(", "))));
    }
    if !light.is_empty() {
        out.push_str(&format!(
            "✅ Зі світлом: {} ({})\n",
            m.esc(&light.join(", ")),
            DaySchedule::format_duration(day.light_minutes())
        ));
    }
    if light.is_empty() && off.is_empty() && maybe.is_empty() {
        out.push_str("❓ Немає даних\n");
    }
    out
}

/// Upcoming days of a schedule (or a note when nothing is published).
pub fn render_days<M: Markup>(
    m: &M,
    data: &ScheduleData,
    today: &str,
    marks: &BTreeMap<String, DayChange>,
) -> String {
    let days = data.upcoming_days(today);
    if days.is_empty() {
        return "ℹ️ Графік на сьогодні ще не опубліковано.\n".to_string();
    }
    days.iter()
        .map(|d| render_day(m, d, marks.get(&d.date).copied()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Full schedule message for a group.
pub fn render_group_schedule<M: Markup>(
    m: &M,
    data: &ScheduleData,
    title: &str,
    fact_update: &str,
    today: &str,
) -> String {
    format!(
        "🏷 {}\n🕐 Оновлено ДТЕК: {}\n\n{}",
        m.bold(title),
        m.esc(fact_update),
        render_days(m, data, today, &BTreeMap::new())
    )
}

/// Group list label: "14.1" or "14.1, 15.1".
pub fn groups_label(ids: &[String]) -> String {
    let mut sorted = ids.to_vec();
    groups::sort_groups(&mut sorted);
    sorted
        .iter()
        .map(|g| groups::short_label(g))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Range label for a set of groups: "1.1 … 18.1".
pub fn groups_range_label(ids: &[String]) -> String {
    let mut sorted = ids.to_vec();
    groups::sort_groups(&mut sorted);
    match (sorted.first(), sorted.last()) {
        (Some(a), Some(b)) if a != b => {
            format!("{} … {}", groups::short_label(a), groups::short_label(b))
        }
        (Some(a), _) => groups::short_label(a),
        _ => String::new(),
    }
}

/// Address card: groups + the yellow box text.
pub fn render_house<M: Markup>(
    m: &M,
    key: &AddressKey,
    house: &HouseInfo,
    update_ts: &str,
    cek_text: Option<&str>,
) -> String {
    let mut out = format!("🏠 {}\n", m.bold(&key.display()));
    if house.groups.is_empty() {
        out.push_str("🏷 Черга: не визначена\n");
    } else {
        out.push_str(&format!(
            "🏷 Черга: {}\n",
            m.bold(&groups_label(&house.groups))
        ));
        if house.groups.len() > 1 {
            out.push_str(
                "ℹ️ Будинок має складну схему живлення: квартири можуть бути в різних чергах.\n",
            );
        }
    }
    out.push('\n');
    let lines = house.status_lines(cek_text);
    for (i, line) in lines.iter().enumerate() {
        if i == 0 && house.has_outage() {
            out.push_str(&m.bold(line));
        } else {
            out.push_str(&m.esc(line));
        }
        out.push('\n');
    }
    if !update_ts.is_empty() {
        out.push_str(&format!(
            "\n🕐 Дата оновлення інформації – {}\n",
            m.esc(update_ts)
        ));
    }
    out
}

/// Notification: schedule of a group changed.
pub fn render_group_change<M: Markup>(
    m: &M,
    title: &str,
    data: &ScheduleData,
    changes: &[(String, DayChange)],
    addresses: &[String],
    today: &str,
) -> String {
    let mut out = format!("🔔 {}\n", m.bold(&format!("Оновлення графіка: {}", title)));
    for a in addresses {
        out.push_str(&format!("📍 {}\n", m.esc(a)));
    }
    out.push('\n');
    let marks: BTreeMap<String, DayChange> = changes.iter().cloned().collect();
    out.push_str(&render_days(m, data, today, &marks));
    out
}

/// Headline for address changes.
pub fn address_change_headline(changes: &[HouseChange]) -> String {
    let mut parts = Vec::new();
    for c in changes {
        parts.push(match c {
            HouseChange::OutageStarted => "🚨 Відключення за вашою адресою".to_string(),
            HouseChange::OutageEnded => {
                "✅ ДТЕК більше не повідомляє про відключення за адресою".to_string()
            }
            HouseChange::OutageUpdated => "✏️ Оновлено інформацію про відключення".to_string(),
            HouseChange::GroupsChanged { old, new } => format!(
                "🔀 Адресу перенесено в іншу чергу: {} → {}",
                if old.is_empty() {
                    "—".to_string()
                } else {
                    groups_label(old)
                },
                if new.is_empty() {
                    "—".to_string()
                } else {
                    groups_label(new)
                }
            ),
        });
    }
    parts.join("\n")
}

/// Notification: outage info / group of an address changed.
pub fn render_address_change<M: Markup>(
    m: &M,
    key: &AddressKey,
    changes: &[HouseChange],
    house: &HouseInfo,
    update_ts: &str,
    cek_text: Option<&str>,
) -> String {
    format!(
        "{}\n\n{}",
        m.bold(&address_change_headline(changes)),
        render_house(m, key, house, update_ts, cek_text)
    )
}

/// Notification: subscribed group vanished from DTEK schedules.
pub fn render_stale_group<M: Markup>(
    m: &M,
    group_id: &str,
    group_title: &str,
    current: &[String],
) -> String {
    let range = groups_range_label(current);
    format!(
        "⚠️ {}\n\nДТЕК змінив поділ на черги: зараз у графіках {} черг ({}). Ви підписані на чергу {}, але оновлень для неї більше не буде.\n\nЩоб і далі отримувати сповіщення:\n🏠 підпишіться на свою адресу — бот сам визначить чергу будинку та повідомлятиме ще й про аварійні відключення;\n📋 або оберіть нову чергу.",
        m.bold(&format!("{} більше не публікується", group_title)),
        current.len(),
        m.esc(&range),
        m.esc(&groups::short_label(group_id)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escaping() {
        assert_eq!(Html.bold("a<b>&"), "<b>a&lt;b&gt;&amp;</b>");
        assert_eq!(DiscordMd.esc("a*b_c"), "a\\*b\\_c");
    }

    #[test]
    fn house_card() {
        let house = HouseInfo {
            groups: vec!["GPV14.1".into()],
            sub_type: "Аварійні <роботи>".into(),
            start_date: "20:12 29.11.2026".into(),
            end_date: "11:30 30.11.2026".into(),
            outage_type: "2".into(),
            ..Default::default()
        };
        let key = AddressKey::new("м. Дніпро", "вул. Конотопська", "27");
        let text = render_house(&Html, &key, &house, "11:17 30.11.2026", None);
        assert!(text.contains("<b>14.1</b>"));
        assert!(text.contains("&lt;роботи&gt;"));
        assert!(text.contains("до 11:30 30.11.2026"));
        assert!(text.contains("Дата оновлення інформації – 11:17 30.11.2026"));
    }

    #[test]
    fn stale_group_text() {
        let current: Vec<String> = (1..=18).map(|i| format!("GPV{}.1", i)).collect();
        let t = render_stale_group(&Plain, "GPV3.2", "Черга 3.2", &current);
        assert!(t.contains("18 черг (1.1 … 18.1)"));
        assert!(t.contains("Ви підписані на чергу 3.2"));
    }
}
