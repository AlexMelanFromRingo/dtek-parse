//! Address data: per-house outage info (the yellow box on the DTEK site),
//! street catalog and fuzzy search.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// `sub_type` DTEK uses for emergency outages without hourly schedules.
pub const EMERGENCY_NO_SCHEDULE: &str =
    "Екстренні відключення (Аварійне без застосування графіку погодинних відключень)";

/// Generic message the site shows when there is no specific outage for the address.
pub const MSG_NO_BLACKOUT: &str = "Якщо в даний момент у вас відсутнє світло, імовірно виникла аварійна ситуація, або діють стабілізаційні або екстрені відключення. Просимо перевірити інформацію через 15 хвилин, саме стільки часу потрібно для оновлення даних на сайті.";
/// Shown for houses served by a housing cooperative / managing company.
pub const MSG_UNDER_DISCON: &str = "Для отримання інформації про графік відключень за Вашою адресою звертайтеся до ОСББ/ЖЕК/Керуючої компанії.";
/// Shown when the schedule says there must be light but there is none.
pub const MSG_EXTRA: &str = "У разі відсутності світла у зоні, що гарантує його наявність (на графіку – білий колір), оформіть заявку на сайті ДТЕК.";
/// Extra warning for emergency outages without schedules.
pub const MSG_EMERGENCY_WARNING: &str = "Увага! Графіки стабілізаційних відключень не діють. Час відновлення світла може змінюватись відповідно до ситуації в енергосистемі та команд НЕК Укренерго.";

/// Per-house information returned by DTEK's `getHomeNum` AJAX call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HouseInfo {
    /// Outage groups (`sub_type_reason`), usually one; several for "complex" houses
    #[serde(default)]
    pub groups: Vec<String>,
    /// Outage reason (empty when there is no current outage)
    #[serde(default)]
    pub sub_type: String,
    /// Outage start ("20:12 29.11.2026")
    #[serde(default)]
    pub start_date: String,
    /// Estimated restoration ("11:30 30.11.2026")
    #[serde(default)]
    pub end_date: String,
    /// "1" = planned repair works, "2" = other (see `sub_type`)
    #[serde(default)]
    pub outage_type: String,
    /// House is managed by a cooperative (ОСББ/ЖЕК)
    #[serde(default)]
    pub voluntarily: bool,
    /// House is served by ЦЕК (another operator)
    #[serde(default)]
    pub cek: bool,
}

/// Kind of change for an address between two observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HouseChange {
    /// An outage appeared for the address
    OutageStarted,
    /// The outage was lifted
    OutageEnded,
    /// Outage details changed (reason / start / estimated restoration)
    OutageUpdated,
    /// The house moved to other group(s)
    GroupsChanged { old: Vec<String>, new: Vec<String> },
}

impl HouseInfo {
    /// Parse one entry of the `data` object of `getHomeNum`.
    pub fn from_json(v: &serde_json::Value) -> Self {
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let truthy = |k: &str| match v.get(k) {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            Some(serde_json::Value::String(s)) => !s.is_empty() && s != "0",
            _ => false,
        };
        let groups = match v.get("sub_type_reason") {
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .filter_map(|g| g.as_str())
                .map(|g| g.trim().to_string())
                .filter(|g| !g.is_empty())
                .collect(),
            Some(serde_json::Value::String(g)) if !g.trim().is_empty() => {
                vec![g.trim().to_string()]
            }
            _ => vec![],
        };
        Self {
            groups,
            sub_type: s("sub_type"),
            start_date: s("start_date"),
            end_date: s("end_date"),
            outage_type: match v.get("type") {
                Some(serde_json::Value::Number(n)) => n.to_string(),
                _ => s("type"),
            },
            voluntarily: truthy("voluntarily"),
            cek: truthy("cek"),
        }
    }

    /// Whether DTEK reports an ongoing outage for this house.
    pub fn has_outage(&self) -> bool {
        !(self.sub_type.is_empty() && self.start_date.is_empty() && self.end_date.is_empty())
    }

    /// Emergency outage without hourly schedules.
    pub fn is_emergency_no_schedule(&self) -> bool {
        self.sub_type == EMERGENCY_NO_SCHEDULE
    }

    /// Human readable reason of the outage.
    pub fn reason(&self) -> String {
        if self.outage_type == "1" {
            "планові ремонтні роботи".to_string()
        } else if self.sub_type.is_empty() {
            "не вказано".to_string()
        } else {
            self.sub_type.clone()
        }
    }

    /// Everything that matters for notifications. Deliberately excludes the
    /// "Дата оновлення інформації" timestamp, which changes on every refresh.
    pub fn fingerprint(&self) -> String {
        let mut groups = self.groups.clone();
        groups.sort();
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            groups.join(","),
            self.sub_type,
            self.start_date,
            self.end_date,
            self.outage_type,
            self.voluntarily,
            self.cek
        )
    }

    /// Meaningful changes from `old` to `self` (empty if only the update time changed).
    pub fn changes_from(&self, old: &HouseInfo) -> Vec<HouseChange> {
        let mut out = Vec::new();
        let mut a = old.groups.clone();
        let mut b = self.groups.clone();
        a.sort();
        b.sort();
        if a != b {
            out.push(HouseChange::GroupsChanged { old: a, new: b });
        }
        match (old.has_outage(), self.has_outage()) {
            (false, true) => out.push(HouseChange::OutageStarted),
            (true, false) => out.push(HouseChange::OutageEnded),
            (true, true)
                if old.sub_type != self.sub_type
                    || old.start_date != self.start_date
                    || old.end_date != self.end_date
                    || old.outage_type != self.outage_type =>
            {
                out.push(HouseChange::OutageUpdated)
            }
            _ => {}
        }
        if out.is_empty() && (old.voluntarily != self.voluntarily || old.cek != self.cek) {
            out.push(HouseChange::OutageUpdated);
        }
        out
    }

    /// Lines of the yellow info box as shown on the DTEK site (plain text).
    /// `cek_text` is the HTML-stripped `getCekText` message for ЦЕК houses.
    pub fn status_lines(&self, cek_text: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        if self.has_outage() {
            lines.push("🚨 За адресою зараз відсутня електроенергія".to_string());
            lines.push(format!("Причина: {}", self.reason()));
            if !self.start_date.is_empty() {
                lines.push(format!("Час початку – {}", self.start_date));
            }
            if !self.end_date.is_empty() {
                lines.push(format!(
                    "Орієнтовний час відновлення – до {}",
                    self.end_date
                ));
            }
            if self.voluntarily && !self.groups.is_empty() {
                lines.push(MSG_UNDER_DISCON.to_string());
            }
            if self.is_emergency_no_schedule() {
                lines.push(format!("⚠️ {}", MSG_EMERGENCY_WARNING));
            }
        } else if self.cek {
            lines.push(match cek_text {
                Some(t) if !t.is_empty() => t.to_string(),
                _ => "Відключення вашого будинку виконує ПрАТ «ПЕЕМ «ЦЕК» за власними графіками."
                    .to_string(),
            });
        } else {
            lines.push(format!("ℹ️ {}", MSG_NO_BLACKOUT));
            if self.voluntarily {
                lines.push(MSG_UNDER_DISCON.to_string());
            }
        }
        lines
    }
}

/// Result of `getHomeNum` for one street.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreetHouses {
    pub city: String,
    pub street: String,
    /// House number -> info, sorted naturally when listed via [`StreetHouses::sorted_houses`]
    pub houses: BTreeMap<String, HouseInfo>,
    /// "Дата оновлення інформації" from DTEK
    #[serde(default)]
    pub update_timestamp: String,
    /// DTEK flag `showCurOutageParam` (whether the yellow box is enabled)
    #[serde(default)]
    pub show_cur_outage: bool,
    /// Unix seconds when the data was fetched
    pub fetched_at: i64,
}

impl StreetHouses {
    /// Parse the full `getHomeNum` answer.
    pub fn from_answer(
        city: &str,
        street: &str,
        answer: &serde_json::Value,
        fetched_at: i64,
    ) -> Self {
        let houses = answer
            .get("data")
            .and_then(|d| d.as_object())
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| (k.clone(), HouseInfo::from_json(v)))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            city: city.to_string(),
            street: street.to_string(),
            houses,
            update_timestamp: answer
                .get("updateTimestamp")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            show_cur_outage: answer
                .get("showCurOutageParam")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            fetched_at,
        }
    }

    /// House numbers in natural order (1, 2, 2/А, 10, ...).
    pub fn sorted_houses(&self) -> Vec<&String> {
        let mut v: Vec<&String> = self.houses.keys().collect();
        v.sort_by(|a, b| house_cmp(a, b));
        v
    }

    /// Find a house by user input (`29а` matches `29/А`).
    pub fn find_house(&self, input: &str) -> Option<&String> {
        let key = normalize_house(input);
        if key.is_empty() {
            return None;
        }
        self.houses.keys().find(|h| normalize_house(h) == key)
    }

    /// Houses whose number starts with the input (for suggestions).
    pub fn suggest_houses(&self, input: &str, limit: usize) -> Vec<&String> {
        let key = normalize_house(input);
        let mut v: Vec<&String> = self
            .houses
            .keys()
            .filter(|h| key.is_empty() || normalize_house(h).starts_with(&key))
            .collect();
        v.sort_by(|a, b| house_cmp(a, b));
        v.truncate(limit);
        v
    }
}

/// Canonical key used to compare house numbers.
pub fn normalize_house(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, ' ' | '/' | '-' | '.' | ',' | '"' | '\'' | '№'))
        .flat_map(|c| c.to_uppercase())
        .map(|c| match c {
            // Latin letters that look like Cyrillic ones
            'A' => 'А',
            'B' => 'В',
            'C' => 'С',
            'E' => 'Е',
            'H' => 'Н',
            'I' => 'І',
            'K' => 'К',
            'M' => 'М',
            'O' => 'О',
            'P' => 'Р',
            'T' => 'Т',
            'X' => 'Х',
            other => other,
        })
        .collect()
}

/// Natural comparison of house numbers.
pub fn house_cmp(a: &str, b: &str) -> Ordering {
    fn split(s: &str) -> (u64, String) {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        let num = digits.parse().unwrap_or(u64::MAX);
        (num, s[digits.len()..].to_string())
    }
    split(a).cmp(&split(b)).then_with(|| a.cmp(b))
}

/// Normalization for fuzzy text search (cities / streets).
pub fn normalize_search(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(|c| c.to_lowercase()) {
        let mapped = match c {
            '\'' | '’' | 'ʼ' | '`' | '´' | '‘' => continue,
            'ї' | 'і' | 'ы' | 'й' => 'и',
            'є' | 'э' | 'ё' => 'е',
            'ґ' => 'г',
            'ъ' => continue,
            '.' | ',' | '-' | '/' | '(' | ')' | '"' | '«' | '»' | '№' => ' ',
            c => c,
        };
        out.push(mapped);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Canonical form of a street / settlement type word (normalized input), e.g.
/// `проспект` → `просп`, `набережна` → `наб`, `місто` → `м`.
fn type_word(t: &str) -> Option<&'static str> {
    Some(match t {
        "м" | "мисто" => "м",
        "с" | "c" | "село" => "с",
        "смт" => "смт",
        "сще" | "ще" | "сщ" | "сел" | "селище" => "сел",
        "рада" => "рада",
        "тг" => "тг",
        "вул" | "вулиця" | "вулица" | "ул" | "улица" => "вул",
        "просп" | "проспект" | "пр" | "прт" => "просп",
        "пров" | "провулок" | "пер" | "переулок" => "пров",
        "пл" | "площа" | "площадь" => "пл",
        "бул" | "бульв" | "бульвар" | "б" | "р" => "бул",
        "наб" | "набережна" | "набережная" => "наб",
        "туп" | "тупик" => "туп",
        "узв" | "узвиз" | "узвоз" => "узв",
        "шосе" | "шоссе" => "шосе",
        "произд" | "проезд" => "произд",
        "майдан" => "майдан",
        "мкр" | "мкрн" | "микрорайон" | "ж" | "жм" | "масив" | "массив" => {
            "мкр"
        }
        "кв" | "квл" | "квартал" => "кв",
        "лин" | "линия" => "лин",
        "дор" | "дорога" => "дор",
        "хут" | "хутир" | "хутор" => "хут",
        "ст" | "станция" => "ст",
        _ => return None,
    })
}

/// Full type words, to recognise a partially typed one ("набереж" → `наб`).
const TYPE_WORDS_FULL: &[(&str, &str)] = &[
    ("вулиця", "вул"),
    ("проспект", "просп"),
    ("провулок", "пров"),
    ("площа", "пл"),
    ("бульвар", "бул"),
    ("набережна", "наб"),
    ("микрорайон", "мкр"),
    ("селище", "сел"),
];

fn is_type(t: &str) -> bool {
    type_word(t).is_some_and(|c| c == t)
}

/// Normalized tokens with type words in canonical form.
fn canon_tokens(s: &str) -> Vec<String> {
    normalize_search(s)
        .split(' ')
        .filter(|t| !t.is_empty())
        .map(|t| {
            type_word(t)
                .map(str::to_string)
                .unwrap_or_else(|| t.to_string())
        })
        .collect()
}

/// Query tokens: like [`canon_tokens`], plus a partially typed type word
/// (4+ letters, unambiguous) becomes its canonical form.
fn canon_query(s: &str) -> Vec<String> {
    canon_tokens(s)
        .into_iter()
        .map(|t| {
            if is_type(&t) || t.chars().count() < 4 {
                return t;
            }
            let mut hits = TYPE_WORDS_FULL
                .iter()
                .filter(|(full, _)| full.starts_with(t.as_str()));
            match (hits.next(), hits.next()) {
                (Some((_, canon)), None) => canon.to_string(),
                _ => t,
            }
        })
        .collect()
}

/// How well a candidate name matches a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchInfo {
    /// Higher is better
    pub score: i64,
    /// Every query word matched a whole word of the name, and every word of the
    /// name (except its leading type, like `вул.` or `м.`) was matched
    pub exact: bool,
}

/// Compare `query` with a city / street name. `None` = no match.
///
/// Type words (`вул`, `просп`, `наб`, …) are optional only at the start of the name:
/// in "вул. Сонячна набережна" the word "набережна" is part of the name and must match,
/// so "Сонячна набережна" and "Сонячна" find different streets.
pub fn match_info(query: &str, candidate: &str) -> Option<MatchInfo> {
    let q = canon_query(query);
    let c = canon_tokens(candidate);
    if q.is_empty() || c.is_empty() {
        return None;
    }
    // Leading type words of the name are optional (keep at least one word required).
    let lead = c.iter().take_while(|t| is_type(t)).count().min(c.len() - 1);
    let joined = c.join(" ");
    let mut used = vec![false; c.len()];
    let mut score: i64 = 0;
    let mut all_exact = true;
    let mut matched_any = false;
    for qt in &q {
        if let Some(i) = (0..c.len()).find(|&i| !used[i] && c[i] == *qt) {
            used[i] = true;
            score += 100;
            matched_any = true;
            continue;
        }
        all_exact = false;
        if let Some(i) = (0..c.len()).find(|&i| !used[i] && c[i].starts_with(qt.as_str())) {
            used[i] = true;
            score += 60;
            matched_any = true;
        } else if joined.contains(qt.as_str()) {
            score += 20;
            matched_any = true;
        } else if !is_type(qt) {
            // a meaningful word the name does not contain
            return None;
        }
    }
    if !matched_any {
        return None;
    }
    let missing = (lead..c.len()).filter(|&i| !used[i]).count() as i64;
    score -= missing * 15;
    let exact = all_exact && missing == 0;
    if exact {
        score += 500;
    }
    Some(MatchInfo { score, exact })
}

/// Score how well `candidate` matches `query` (higher is better, None = no match).
pub fn match_score(query: &str, candidate: &str) -> Option<i64> {
    match_info(query, candidate).map(|m| m.score)
}

/// Settlement type weight: cities first, then towns, then villages.
fn settlement_weight(city: &str) -> i64 {
    let lower = city.to_lowercase();
    if lower.starts_with("м.") {
        40
    } else if lower.starts_with("смт") || lower.starts_with("с-ще") {
        20
    } else {
        0
    }
}

/// Searchable catalog of cities and streets (from `DisconSchedule.streets`).
#[derive(Debug, Clone, Default)]
pub struct StreetCatalog {
    /// Content hash (stable while the catalog does not change)
    pub version: String,
    /// Sorted city names
    pub cities: Vec<String>,
    /// Sorted streets per city (same index as `cities`)
    pub streets: Vec<Vec<String>>,
}

impl StreetCatalog {
    /// Build from the city -> streets map.
    pub fn new(map: &BTreeMap<String, Vec<String>>, version: String) -> Self {
        let mut cities: Vec<String> = map.keys().cloned().collect();
        cities.sort();
        let streets = cities
            .iter()
            .map(|c| {
                let mut s = map.get(c).cloned().unwrap_or_default();
                s.sort();
                s.dedup();
                s
            })
            .collect();
        Self {
            version,
            cities,
            streets,
        }
    }

    /// Short version tag used inside callback data.
    pub fn tag(&self) -> &str {
        &self.version[..self.version.len().min(6)]
    }

    pub fn city(&self, ci: usize) -> Option<&str> {
        self.cities.get(ci).map(|s| s.as_str())
    }

    pub fn street(&self, ci: usize, si: usize) -> Option<&str> {
        self.streets.get(ci)?.get(si).map(|s| s.as_str())
    }

    pub fn city_index(&self, city: &str) -> Option<usize> {
        self.cities.binary_search_by(|c| c.as_str().cmp(city)).ok()
    }

    pub fn street_index(&self, ci: usize, street: &str) -> Option<usize> {
        self.streets
            .get(ci)?
            .binary_search_by(|s| s.as_str().cmp(street))
            .ok()
    }

    /// Whether the city has no street list (houses are listed directly).
    pub fn city_without_streets(&self, ci: usize) -> bool {
        self.streets
            .get(ci)
            .is_some_and(|s| s.is_empty() || (s.len() == 1 && s[0].is_empty()))
    }

    fn scored_cities(&self, query: &str) -> Vec<(i64, bool, usize)> {
        let mut scored: Vec<(i64, bool, usize)> = self
            .cities
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                match_info(query, c).map(|m| (m.score + settlement_weight(c), m.exact, i))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| self.cities[a.2].cmp(&self.cities[b.2]))
        });
        scored
    }

    fn scored_streets(&self, ci: usize, query: &str) -> Vec<(i64, bool, usize)> {
        let Some(streets) = self.streets.get(ci) else {
            return vec![];
        };
        let mut scored: Vec<(i64, bool, usize)> = streets
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                // corner addresses ("ріг ...") are rarely what users want; rank them lower
                let penalty = if s.starts_with("ріг ") { 30 } else { 0 };
                match_info(query, s).map(|m| (m.score - penalty, m.exact, i))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| streets[a.2].cmp(&streets[b.2])));
        scored
    }

    /// The only candidate that matches exactly, if there is exactly one.
    fn single_exact(scored: &[(i64, bool, usize)]) -> Option<usize> {
        let mut exact = scored.iter().filter(|(_, e, _)| *e);
        match (exact.next(), exact.next()) {
            (Some(&(_, _, i)), None) => Some(i),
            _ => None,
        }
    }

    /// The exact single match, or else a top result that strictly outranks the rest.
    fn single_best(scored: &[(i64, bool, usize)]) -> Option<usize> {
        Self::single_exact(scored).or_else(|| match (scored.first(), scored.get(1)) {
            (Some(&(_, _, i)), None) => Some(i),
            (Some(&(a, _, i)), Some(&(b, _, _))) if a > b => Some(i),
            _ => None,
        })
    }

    /// Settlement for a one-line address: [`Self::confident_city`] or a clear leader.
    pub fn best_city(&self, query: &str) -> Option<usize> {
        Self::single_best(&self.scored_cities(query))
    }

    /// Street for a one-line address: [`Self::confident_street`] or a clear leader.
    pub fn best_street(&self, ci: usize, query: &str) -> Option<usize> {
        Self::single_best(&self.scored_streets(ci, query))
    }

    /// Fuzzy city search -> city indices, best first.
    pub fn search_cities(&self, query: &str, limit: usize) -> Vec<usize> {
        self.scored_cities(query)
            .into_iter()
            .take(limit)
            .map(|(_, _, i)| i)
            .collect()
    }

    /// The settlement the query unambiguously names (exactly one full match).
    pub fn confident_city(&self, query: &str) -> Option<usize> {
        Self::single_exact(&self.scored_cities(query))
    }

    /// Fuzzy street search within a city -> street indices, best first.
    pub fn search_streets(&self, ci: usize, query: &str, limit: usize) -> Vec<usize> {
        self.scored_streets(ci, query)
            .into_iter()
            .take(limit)
            .map(|(_, _, i)| i)
            .collect()
    }

    /// The street the query unambiguously names within a city (exactly one full match).
    pub fn confident_street(&self, ci: usize, query: &str) -> Option<usize> {
        Self::single_exact(&self.scored_streets(ci, query))
    }
}

/// Fully qualified address of a single house.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AddressKey {
    pub city: String,
    pub street: String,
    pub house: String,
}

impl AddressKey {
    pub fn new(city: &str, street: &str, house: &str) -> Self {
        Self {
            city: city.to_string(),
            street: street.to_string(),
            house: house.to_string(),
        }
    }

    /// "м. Дніпро, вул. Конотопська, 27"
    pub fn display(&self) -> String {
        if self.street.is_empty() {
            format!("{}, {}", self.city, self.house)
        } else {
            format!("{}, {}, {}", self.city, self.street, self.house)
        }
    }
}

/// Strip HTML tags and decode the few entities DTEK uses.
pub fn strip_html(s: &str) -> String {
    let with_breaks = s
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n")
        .replace("</br>", "\n");
    let mut out = String::with_capacity(with_breaks.len());
    let mut in_tag = false;
    for c in with_breaks.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn house(json: &str) -> HouseInfo {
        HouseInfo::from_json(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn parses_house_entry() {
        let h = house(
            r#"{"sub_type":"Екстренні відключення (Аварійне без застосування графіку погодинних відключень)","start_date":"20:12 29.11.2026","end_date":"11:30 30.11.2026","type":"2","sub_type_reason":["GPV14.1"],"voluntarily":null,"cek":null}"#,
        );
        assert_eq!(h.groups, vec!["GPV14.1"]);
        assert!(h.has_outage());
        assert!(h.is_emergency_no_schedule());
        assert!(!h.voluntarily && !h.cek);
        let lines = h.status_lines(None).join("\n");
        assert!(lines.contains("до 11:30 30.11.2026"));
        assert!(lines.contains("Графіки стабілізаційних відключень не діють"));
    }

    #[test]
    fn only_meaningful_changes_count() {
        let quiet = house(
            r#"{"sub_type":"","start_date":"","end_date":"","type":"","sub_type_reason":["GPV16.1"],"voluntarily":null,"cek":null}"#,
        );
        assert!(quiet.changes_from(&quiet.clone()).is_empty());

        let outage = house(
            r#"{"sub_type":"Аварійні","start_date":"10:00 30.11.2026","end_date":"12:00 30.11.2026","type":"2","sub_type_reason":["GPV16.1"]}"#,
        );
        assert_eq!(
            outage.changes_from(&quiet),
            vec![HouseChange::OutageStarted]
        );
        assert_eq!(quiet.changes_from(&outage), vec![HouseChange::OutageEnded]);

        let mut later = outage.clone();
        later.end_date = "14:00 30.11.2026".into();
        assert_eq!(
            later.changes_from(&outage),
            vec![HouseChange::OutageUpdated]
        );

        let mut moved = quiet.clone();
        moved.groups = vec!["GPV2.1".into()];
        assert!(matches!(
            moved.changes_from(&quiet)[0],
            HouseChange::GroupsChanged { .. }
        ));
        assert_ne!(moved.fingerprint(), quiet.fingerprint());
    }

    #[test]
    fn house_matching() {
        let answer = serde_json::json!({
            "result": true,
            "data": {"29": {"sub_type_reason": ["GPV14.1"]}, "29/А": {"sub_type_reason": ["GPV14.1"]}, "3": {}, "10": {}},
            "updateTimestamp": "11:17 30.11.2026",
            "showCurOutageParam": true
        });
        let s = StreetHouses::from_answer("м. Дніпро", "вул. Конотопська", &answer, 0);
        assert_eq!(s.find_house("29а").map(|s| s.as_str()), Some("29/А"));
        assert_eq!(s.find_house("29 A").map(|s| s.as_str()), Some("29/А"));
        assert_eq!(s.find_house("29").map(|s| s.as_str()), Some("29"));
        assert_eq!(s.sorted_houses(), vec!["3", "10", "29", "29/А"]);
        assert_eq!(s.update_timestamp, "11:17 30.11.2026");
    }

    #[test]
    fn fuzzy_search() {
        let map = BTreeMap::from([
            (
                "м. Дніпро".to_string(),
                vec![
                    "вул. Конотопська".to_string(),
                    "пров. Конотопський".to_string(),
                    "просп. Дмитра Яворницького".to_string(),
                    "ріг вул. Столярова/пр. Дмитра Яворницького".to_string(),
                ],
            ),
            (
                "с. Дніпровське".to_string(),
                vec!["вул. Центральна".to_string()],
            ),
            (
                "с. Новопавлівка".to_string(),
                vec!["вул. Шкільна".to_string()],
            ),
        ]);
        let cat = StreetCatalog::new(&map, "abcdef123".into());
        let cities = cat.search_cities("дніпро", 5);
        assert_eq!(cat.city(cities[0]), Some("м. Дніпро"));
        assert_eq!(cities.len(), 2);
        // transliteration-ish input still works
        assert_eq!(
            cat.city(cat.search_cities("Днипро", 5)[0]),
            Some("м. Дніпро")
        );
        let ci = cat.city_index("м. Дніпро").unwrap();
        let streets = cat.search_streets(ci, "Конотоп", 5);
        assert_eq!(cat.street(ci, streets[0]), Some("вул. Конотопська"));
        let streets = cat.search_streets(ci, "яворницького", 5);
        assert_eq!(
            cat.street(ci, streets[0]),
            Some("просп. Дмитра Яворницького")
        );
        assert!(cat.search_cities("zzz", 5).is_empty());
        assert_eq!(cat.tag(), "abcdef");
    }

    fn dnipro_catalog() -> StreetCatalog {
        let streets = [
            "вул. Сонячна набережна",
            "пров. Сонячний",
            "вул. Сонячна",
            "вул. Набережна",
            "вул. Набережна Перемоги",
            "вул. Січеславська Набережна",
            "ріг вул.Набережна Перемоги/пл. Перемоги",
            "вул. Конотопська",
            "пров. Конотопський",
            "просп. Дмитра Яворницького",
            "вул. Яворницького",
            "пров. Яворницького",
        ];
        let map = BTreeMap::from([
            (
                "м. Дніпро".to_string(),
                streets.iter().map(|s| s.to_string()).collect(),
            ),
            (
                "с. Дніпровське".to_string(),
                vec!["вул. Шкільна".to_string()],
            ),
            (
                "с-ще Дніпровське".to_string(),
                vec!["вул. Миру".to_string()],
            ),
            ("с. Дніпрове".to_string(), vec!["вул. Миру".to_string()]),
        ]);
        StreetCatalog::new(&map, "abcdef".into())
    }

    #[test]
    fn multi_word_streets() {
        let cat = dnipro_catalog();
        let ci = cat.city_index("м. Дніпро").unwrap();
        let name = |si: Option<usize>| si.and_then(|si| cat.street(ci, si)).map(str::to_string);
        let top = |q: &str| name(cat.search_streets(ci, q, 5).first().copied());

        // the reported case: both words must count, "набережна" is part of the name here
        for q in [
            "Сонячна Набережна",
            "сонячна набережна",
            "Сонячна наб",
            "вул Сонячна набережна",
        ] {
            assert_eq!(
                top(q).as_deref(),
                Some("вул. Сонячна набережна"),
                "query {q}"
            );
            assert_eq!(
                name(cat.confident_street(ci, q)).as_deref(),
                Some("вул. Сонячна набережна"),
                "query {q}"
            );
        }
        assert_eq!(
            name(cat.confident_street(ci, "Сонячна")).as_deref(),
            Some("вул. Сонячна")
        );
        assert_eq!(
            name(cat.confident_street(ci, "Набережна Перемоги")).as_deref(),
            Some("вул. Набережна Перемоги")
        );
        assert_eq!(
            name(cat.confident_street(ci, "Січеславська набережна")).as_deref(),
            Some("вул. Січеславська Набережна")
        );
        assert_eq!(
            name(cat.confident_street(ci, "Набережна")).as_deref(),
            Some("вул. Набережна")
        );
        assert_eq!(
            name(cat.confident_street(ci, "вулиця Конотопська")).as_deref(),
            Some("вул. Конотопська")
        );
        // ambiguous: two exact candidates -> the user chooses
        assert_eq!(cat.confident_street(ci, "Яворницького"), None);
        assert_eq!(
            cat.best_street(ci, "Яворницького"),
            None,
            "tie: let the user choose"
        );
        assert_eq!(
            name(cat.best_street(ci, "Сонячна набереж")).as_deref(),
            Some("вул. Сонячна набережна")
        );
        assert_eq!(
            top("проспект Яворницького").as_deref(),
            Some("просп. Дмитра Яворницького")
        );
        // a partially typed word still finds streets
        assert!(cat.search_streets(ci, "сонячн", 5).len() >= 3);
        assert!(
            cat.search_streets(ci, "Сонячна набереж", 5)
                .first()
                .is_some_and(|&si| cat.streets[ci][si] == "вул. Сонячна набережна")
        );
    }

    #[test]
    fn confident_city() {
        let cat = dnipro_catalog();
        for q in ["Дніпро", "днипро", "м. Дніпро", "місто Дніпро"] {
            assert_eq!(
                cat.confident_city(q).map(|i| cat.cities[i].as_str()),
                Some("м. Дніпро"),
                "query {q}"
            );
        }
        // "Дніпровське" is both a village and a settlement -> ask
        assert_eq!(cat.confident_city("Дніпровське"), None);
        assert_eq!(
            cat.best_city("Дніпр").map(|i| cat.cities[i].as_str()),
            Some("м. Дніпро")
        );
        assert_eq!(cat.search_cities("Дніпровське", 5).len(), 2);
    }

    #[test]
    fn html_stripping() {
        assert_eq!(
            strip_html("a<br />b <a href=\"x\">тут</a>.&nbsp;"),
            "a\nb тут."
        );
    }
}
