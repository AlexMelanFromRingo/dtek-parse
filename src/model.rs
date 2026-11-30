//! Core schedule data types and time helpers.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// IANA name of the time zone DTEK schedules are published in.
pub const KYIV_TZ: &str = "Europe/Kyiv";

fn kyiv_tz() -> jiff::tz::TimeZone {
    // `tzdb-bundle-always` guarantees the zone is available even on hosts without tzdata.
    jiff::tz::TimeZone::get(KYIV_TZ)
        .unwrap_or_else(|_| jiff::tz::TimeZone::fixed(jiff::tz::offset(2)))
}

/// Kyiv local date (`YYYY-MM-DD`) and ISO weekday (1 = Monday) for a Unix timestamp.
pub fn kyiv_date(ts: i64) -> (String, i8) {
    let zoned = jiff::Timestamp::from_second(ts)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(kyiv_tz());
    (
        zoned.strftime("%Y-%m-%d").to_string(),
        zoned.weekday().to_monday_one_offset(),
    )
}

/// Today's date in Kyiv as `YYYY-MM-DD`.
pub fn kyiv_today() -> String {
    kyiv_date(Utc::now().timestamp()).0
}

/// Format a UTC timestamp as Kyiv local time with the given strftime pattern.
pub fn kyiv_format(ts: DateTime<Utc>, pattern: &str) -> String {
    jiff::Timestamp::from_second(ts.timestamp())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(kyiv_tz())
        .strftime(pattern)
        .to_string()
}

/// Ukrainian weekday name for an ISO weekday (1 = Monday).
pub fn weekday_name_uk(iso: i8) -> &'static str {
    match iso {
        1 => "Понеділок",
        2 => "Вівторок",
        3 => "Середа",
        4 => "Четвер",
        5 => "П'ятниця",
        6 => "Субота",
        7 => "Неділя",
        _ => "",
    }
}

/// `2026-11-30` -> `30.11.2026`
pub fn date_dmy(date: &str) -> String {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() == 3 {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        date.to_string()
    }
}

/// Outage status values from DTEK website
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutageStatus {
    /// Power is ON
    Yes,
    /// Power is OFF (scheduled outage)
    No,
    /// Power MIGHT be off (possible outage)
    Maybe,
    /// First 30 min OFF, second 30 min ON
    First,
    /// First 30 min ON, second 30 min OFF
    Second,
    /// First 30 min MIGHT be off
    Mfirst,
    /// Second 30 min MIGHT be off
    Msecond,
    /// Unknown status
    #[serde(other)]
    Unknown,
}

impl OutageStatus {
    /// Parse status from string
    pub fn parse(s: &str) -> Self {
        match s {
            "yes" => Self::Yes,
            "no" => Self::No,
            "maybe" => Self::Maybe,
            "first" => Self::First,
            "second" => Self::Second,
            "mfirst" => Self::Mfirst,
            "msecond" => Self::Msecond,
            _ => Self::Unknown,
        }
    }

    /// Get human-readable description with emoji
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Yes => "✅ Є СВІТЛО",
            Self::No => "❌ ВІДКЛЮЧЕННЯ",
            Self::Maybe => "⚠️ Можливе відключення",
            Self::First => "⬅️ Відключення перші 30 хв",
            Self::Second => "➡️ Відключення другі 30 хв",
            Self::Mfirst => "⚠️ Можливе відкл. (перші 30 хв)",
            Self::Msecond => "⚠️ Можливе відкл. (другі 30 хв)",
            Self::Unknown => "❓ Невідомо",
        }
        .to_string()
    }

    /// Short emoji for compact grids.
    pub fn emoji(&self) -> &'static str {
        match self {
            Self::Yes => "✅",
            Self::No => "❌",
            Self::Maybe | Self::Mfirst | Self::Msecond => "⚠️",
            Self::First => "⬅️",
            Self::Second => "➡️",
            Self::Unknown => "❓",
        }
    }

    /// Check if power is definitely OFF (at least partially)
    pub fn is_off(&self) -> bool {
        matches!(self, Self::No | Self::First | Self::Second)
    }

    /// Check if outage is possible
    pub fn is_maybe_off(&self) -> bool {
        matches!(self, Self::Maybe | Self::Mfirst | Self::Msecond)
    }

    /// Check if power is ON (full hour)
    pub fn is_on(&self) -> bool {
        matches!(self, Self::Yes)
    }

    /// Check if there is ANY light during this hour (full or partial)
    pub fn has_light(&self) -> bool {
        matches!(self, Self::Yes | Self::First | Self::Second)
    }
}

/// Single hour schedule entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HourSchedule {
    /// Hour (0-23)
    pub hour: u8,
    /// Time range string (e.g., "00:00-01:00")
    pub time_range: String,
    /// Outage status
    pub status: OutageStatus,
}

/// Day schedule (24 hours)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaySchedule {
    /// Date as Unix timestamp (Kyiv midnight)
    pub timestamp: i64,
    /// Date string (e.g., "2025-12-18")
    pub date: String,
    /// Day of week (Ukrainian)
    pub day_of_week: String,
    /// Hourly schedules
    pub hours: Vec<HourSchedule>,
}

impl DaySchedule {
    /// Build a day from DTEK's `{"1": "yes", ..., "24": "no"}` object.
    pub fn from_fact(timestamp: i64, hours_json: &serde_json::Value) -> Self {
        let (date, weekday) = kyiv_date(timestamp);
        let hours = (1..=24u8)
            .map(|hour| {
                let status = hours_json
                    .get(hour.to_string())
                    .and_then(|v| v.as_str())
                    .map(OutageStatus::parse)
                    .unwrap_or(OutageStatus::Unknown);
                HourSchedule {
                    hour: hour - 1,
                    time_range: format!("{:02}:00-{:02}:00", hour - 1, hour),
                    status,
                }
            })
            .collect();
        Self {
            timestamp,
            date,
            day_of_week: weekday_name_uk(weekday).to_string(),
            hours,
        }
    }

    /// Get hours with power OFF
    pub fn get_off_hours(&self) -> Vec<&HourSchedule> {
        self.hours.iter().filter(|h| h.status.is_off()).collect()
    }

    /// Get hours with possible outage
    pub fn get_maybe_hours(&self) -> Vec<&HourSchedule> {
        self.hours
            .iter()
            .filter(|h| h.status.is_maybe_off())
            .collect()
    }

    /// Get hours with power ON (including partial hours)
    pub fn get_on_hours(&self) -> Vec<&HourSchedule> {
        self.hours.iter().filter(|h| h.status.has_light()).collect()
    }

    /// Same statuses hour-by-hour.
    pub fn same_statuses(&self, other: &DaySchedule) -> bool {
        self.hours.len() == other.hours.len()
            && self
                .hours
                .iter()
                .zip(&other.hours)
                .all(|(a, b)| a.hour == b.hour && a.status == b.status)
    }

    /// Format schedule as compact string (one line per hour)
    pub fn format_compact(&self) -> String {
        let mut result = format!("📅 {} ({})\n", self.date, self.day_of_week);
        for hour in &self.hours {
            result.push_str(&format!(
                "{} {}\n",
                hour.time_range,
                hour.status.to_display_string()
            ));
        }
        result
    }

    fn outage_start_minute(status: &OutageStatus) -> u16 {
        match status {
            OutageStatus::Second | OutageStatus::Msecond => 30,
            _ => 0,
        }
    }

    fn outage_end_minute(status: &OutageStatus) -> u16 {
        match status {
            OutageStatus::First | OutageStatus::Mfirst => 30,
            _ => 60,
        }
    }

    fn light_start_minute(status: &OutageStatus) -> u16 {
        match status {
            OutageStatus::First => 30,
            _ => 0,
        }
    }

    fn light_end_minute(status: &OutageStatus) -> u16 {
        match status {
            OutageStatus::Second => 30,
            _ => 60,
        }
    }

    fn count_minutes_for<F, G>(hours: &[&HourSchedule], start_fn: F, end_fn: G) -> u32
    where
        F: Fn(&OutageStatus) -> u16,
        G: Fn(&OutageStatus) -> u16,
    {
        hours
            .iter()
            .map(|h| (end_fn(&h.status) - start_fn(&h.status)) as u32)
            .sum()
    }

    /// Format a duration in minutes as "Xг" or "Xг Yхв"
    pub fn format_duration(minutes: u32) -> String {
        let h = minutes / 60;
        let m = minutes % 60;
        match (h, m) {
            (0, m) => format!("{}хв", m),
            (h, 0) => format!("{}г", h),
            (h, m) => format!("{}г {}хв", h, m),
        }
    }

    fn merge_ranges_with<F, G>(hours: &[&HourSchedule], start_fn: F, end_fn: G) -> Vec<String>
    where
        F: Fn(&OutageStatus) -> u16,
        G: Fn(&OutageStatus) -> u16,
    {
        let Some(first) = hours.first() else {
            return vec![];
        };
        let fmt =
            |s: u16, e: u16| format!("{:02}:{:02}-{:02}:{:02}", s / 60, s % 60, e / 60, e % 60);

        let mut merged = Vec::new();
        let mut start_mins = (first.hour as u16) * 60 + start_fn(&first.status);
        let mut end_mins = (first.hour as u16) * 60 + end_fn(&first.status);

        for h in hours.iter().skip(1) {
            let h_start = (h.hour as u16) * 60 + start_fn(&h.status);
            let h_end = (h.hour as u16) * 60 + end_fn(&h.status);
            if h_start == end_mins {
                end_mins = h_end;
            } else {
                merged.push(fmt(start_mins, end_mins));
                start_mins = h_start;
                end_mins = h_end;
            }
        }
        merged.push(fmt(start_mins, end_mins));
        merged
    }

    /// Merged outage ranges (definite outages).
    pub fn outage_ranges(&self) -> Vec<String> {
        Self::merge_ranges_with(
            &self.get_off_hours(),
            Self::outage_start_minute,
            Self::outage_end_minute,
        )
    }

    /// Merged possible-outage ranges.
    pub fn maybe_ranges(&self) -> Vec<String> {
        Self::merge_ranges_with(
            &self.get_maybe_hours(),
            Self::outage_start_minute,
            Self::outage_end_minute,
        )
    }

    /// Merged light ranges.
    pub fn light_ranges(&self) -> Vec<String> {
        Self::merge_ranges_with(
            &self.get_on_hours(),
            Self::light_start_minute,
            Self::light_end_minute,
        )
    }

    /// Total minutes with light.
    pub fn light_minutes(&self) -> u32 {
        Self::count_minutes_for(
            &self.get_on_hours(),
            Self::light_start_minute,
            Self::light_end_minute,
        )
    }

    /// Total minutes without light.
    pub fn outage_minutes(&self) -> u32 {
        Self::count_minutes_for(
            &self.get_off_hours(),
            Self::outage_start_minute,
            Self::outage_end_minute,
        )
    }

    /// Human header: "Понеділок, 30.11.2026"
    pub fn header(&self) -> String {
        if self.day_of_week.is_empty() {
            date_dmy(&self.date)
        } else {
            format!("{}, {}", self.day_of_week, date_dmy(&self.date))
        }
    }

    /// Format only outages (for notifications)
    pub fn format_outages_only(&self) -> Option<String> {
        let off = self.outage_ranges();
        let maybe = self.maybe_ranges();
        if off.is_empty() && maybe.is_empty() {
            return None;
        }
        let mut result = format!("📅 {}:\n", self.header());
        if !off.is_empty() {
            result.push_str(&format!("  ❌ {}\n", off.join(", ")));
        }
        if !maybe.is_empty() {
            result.push_str(&format!("  ⚠️ {}\n", maybe.join(", ")));
        }
        Some(result)
    }

    /// Format schedule showing both outages and light periods (plain text)
    pub fn format_schedule(&self) -> String {
        let mut result = format!("📅 {}:\n", self.header());
        let light = self.light_ranges();
        let off = self.outage_ranges();
        let maybe = self.maybe_ranges();

        if !light.is_empty() {
            result.push_str(&format!(
                "  ✅ {} ({})\n",
                light.join(", "),
                Self::format_duration(self.light_minutes())
            ));
        }
        if !off.is_empty() {
            result.push_str(&format!(
                "  ❌ {} ({})\n",
                off.join(", "),
                Self::format_duration(self.outage_minutes())
            ));
        }
        if !maybe.is_empty() {
            result.push_str(&format!("  ⚠️ {}\n", maybe.join(", ")));
        }
        if light.is_empty() && off.is_empty() && maybe.is_empty() {
            result.push_str("  ❓ Немає даних\n");
        }
        result
    }
}

/// Kind of change for a single day of a schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DayChange {
    /// The day did not exist in the previous snapshot (e.g. tomorrow got published)
    New,
    /// The day existed but hour statuses differ
    Changed,
}

/// Complete schedule data for a group
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleData {
    /// Address (if searched by address)
    pub address: Option<String>,
    /// Outage group (e.g., "GPV1.1")
    pub group: String,
    /// Group display name (e.g. "Черга 1.1")
    pub group_name: String,
    /// Last update time from DTEK
    pub update_time: String,
    /// When this data was fetched
    pub fetched_at: DateTime<Utc>,
    /// Daily schedules keyed by date (YYYY-MM-DD)
    pub schedules: HashMap<String, DaySchedule>,
}

impl ScheduleData {
    /// Get schedule for a specific date
    pub fn get_day(&self, date: &str) -> Option<&DaySchedule> {
        self.schedules.get(date)
    }

    /// Get all dates sorted
    pub fn get_sorted_dates(&self) -> Vec<&String> {
        let mut dates: Vec<_> = self.schedules.keys().collect();
        dates.sort();
        dates
    }

    /// Days from `today` (inclusive) onwards, sorted.
    pub fn upcoming_days(&self, today: &str) -> Vec<&DaySchedule> {
        let mut days: Vec<&DaySchedule> = self
            .schedules
            .values()
            .filter(|d| d.date.as_str() >= today)
            .collect();
        days.sort_by(|a, b| a.date.cmp(&b.date));
        days
    }

    /// Format full schedule (CLI)
    pub fn format_full(&self) -> String {
        let mut result = String::new();
        result.push_str("══════════════════════════════════════\n");
        if let Some(addr) = &self.address {
            result.push_str(&format!("📍 Адреса: {}\n", addr));
        }
        result.push_str(&format!("🏷️ Група: {}\n", self.group_name));
        result.push_str(&format!("🕐 Оновлено: {}\n", self.update_time));
        result.push_str("══════════════════════════════════════\n\n");
        for date in self.get_sorted_dates() {
            if let Some(day) = self.schedules.get(date) {
                result.push_str(&day.format_compact());
                result.push('\n');
            }
        }
        result
    }

    /// Plain text summary (CLI / fallback)
    pub fn format_telegram(&self) -> String {
        let mut result = format!(
            "🏷️ {}\n🕐 Оновлено: {}\n",
            self.group_name, self.update_time
        );
        result.push_str("━━━━━━━━━━━━━━━━━━━━\n\n");
        for date in self.get_sorted_dates() {
            if let Some(day) = self.schedules.get(date) {
                result.push_str(&day.format_schedule());
                result.push('\n');
            }
        }
        result
    }

    /// Days that are new or changed compared to `previous`, ignoring days before `today`
    /// (DTEK drops past days at midnight; that must not trigger notifications).
    pub fn changed_days(&self, previous: &ScheduleData, today: &str) -> Vec<(String, DayChange)> {
        let mut changes: Vec<(String, DayChange)> = self
            .schedules
            .values()
            .filter(|day| day.date.as_str() >= today)
            .filter_map(|day| match previous.schedules.get(&day.date) {
                None => Some((day.date.clone(), DayChange::New)),
                Some(old) if !day.same_statuses(old) => {
                    Some((day.date.clone(), DayChange::Changed))
                }
                Some(_) => None,
            })
            .collect();
        changes.sort();
        changes
    }

    /// Backwards compatible change check (any upcoming day new or changed).
    pub fn has_changes_from(&self, other: &ScheduleData) -> bool {
        !self.changed_days(other, &kyiv_today()).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(ts: i64, statuses: &[&str]) -> DaySchedule {
        let mut obj = serde_json::Map::new();
        for (i, s) in statuses.iter().enumerate() {
            obj.insert(
                (i + 1).to_string(),
                serde_json::Value::String(s.to_string()),
            );
        }
        DaySchedule::from_fact(ts, &serde_json::Value::Object(obj))
    }

    #[test]
    fn kyiv_dates_respect_dst() {
        // 2026-11-30 00:00 Kyiv (winter, UTC+2) = 2026-11-29T22:00Z
        assert_eq!(kyiv_date(1795989600), ("2026-11-30".to_string(), 1));
        // 2026-07-01 00:00 Kyiv (summer, UTC+3) = 2026-06-30T21:00Z
        assert_eq!(kyiv_date(1782853200).0, "2026-07-01");
    }

    #[test]
    fn status_helpers() {
        assert!(OutageStatus::Yes.is_on());
        assert!(OutageStatus::No.is_off());
        assert!(OutageStatus::Maybe.is_maybe_off());
        assert_eq!(OutageStatus::parse("mfirst"), OutageStatus::Mfirst);
        assert_eq!(OutageStatus::parse("???"), OutageStatus::Unknown);
    }

    #[test]
    fn merges_half_hours() {
        let mut s = vec!["yes"; 24];
        s[1] = "no"; // 01-02
        s[2] = "no"; // 02-03
        s[3] = "first"; // 03:00-03:30 off
        let d = day(1795989600, &s);
        assert_eq!(d.outage_ranges(), vec!["01:00-03:30"]);
        assert_eq!(d.outage_minutes(), 150);
        assert_eq!(d.light_ranges(), vec!["00:00-01:00", "03:30-24:00"]);
        assert_eq!(DaySchedule::format_duration(150), "2г 30хв");
        assert_eq!(DaySchedule::format_duration(30), "30хв");
    }

    #[test]
    fn changed_days_ignores_past_and_detects_new() {
        let today_ts = 1795989600; // 2026-11-30
        let tomorrow_ts = today_ts + 86400;
        let yesterday_ts = today_ts - 86400;
        let mk = |days: Vec<DaySchedule>| ScheduleData {
            address: None,
            group: "GPV1.1".into(),
            group_name: "Черга 1.1".into(),
            update_time: String::new(),
            fetched_at: Utc::now(),
            schedules: days.into_iter().map(|d| (d.date.clone(), d)).collect(),
        };
        let base = vec!["yes"; 24];
        let mut changed = base.clone();
        changed[5] = "no";

        let old = mk(vec![day(yesterday_ts, &base), day(today_ts, &base)]);
        // yesterday dropped, today unchanged -> nothing to report
        let new = mk(vec![day(today_ts, &base)]);
        assert!(new.changed_days(&old, "2026-11-30").is_empty());
        // tomorrow published
        let new = mk(vec![day(today_ts, &base), day(tomorrow_ts, &base)]);
        assert_eq!(
            new.changed_days(&old, "2026-11-30"),
            vec![("2026-12-01".into(), DayChange::New)]
        );
        // today changed
        let new = mk(vec![day(today_ts, &changed)]);
        assert_eq!(
            new.changed_days(&old, "2026-11-30"),
            vec![("2026-11-30".into(), DayChange::Changed)]
        );
    }
}
