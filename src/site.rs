//! DTEK website client.
//!
//! The site is protected by Incapsula. Plain `curl` with its default user agent passes,
//! while HTTP clients pretending to be a browser (UA/TLS fingerprint mismatch) get a
//! ~200 byte challenge page. All requests therefore go through the `curl` binary
//! (or curl-impersonate when installed), sharing one cookie jar per [`DtekSession`].
//!
//! Everything here is blocking; async callers should use `tokio::task::spawn_blocking`.

use crate::address::{StreetHouses, strip_html};
use crate::groups;
use crate::model::{DaySchedule, ScheduleData};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Site origin.
pub const BASE_URL: &str = "https://www.dtek-dnem.com.ua";
/// Shutdowns page path.
pub const SHUTDOWNS_PATH: &str = "/ua/shutdowns";

/// Minimum valid HTML size (Incapsula blocks return ~200-900 bytes)
const MIN_VALID_SIZE: usize = 10_000;
/// Page fetch attempts
const MAX_PAGE_ATTEMPTS: usize = 8;
/// curl timeout per request (seconds)
const CURL_TIMEOUT_SECS: &str = "40";
/// Re-establish the session after this long even if it still works
const SESSION_MAX_AGE: Duration = Duration::from_secs(6 * 3600);

static JAR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Parsed `DisconSchedule.fact` / `preset` data.
#[derive(Debug, Clone, Default)]
pub struct ScheduleSnapshot {
    /// DTEK "update" string of the fact data ("29.11.2026 21:03")
    pub fact_update: String,
    /// Group id -> schedule
    pub schedules: HashMap<String, ScheduleData>,
    /// Group id -> display name ("Черга 14.1", "ЦЕК 2.1")
    pub group_names: BTreeMap<String, String>,
}

/// Everything extracted from the shutdowns page.
#[derive(Debug, Clone, Default)]
pub struct PageData {
    pub snapshot: ScheduleSnapshot,
    /// City -> streets
    pub streets: BTreeMap<String, Vec<String>>,
    /// Raw `DisconSchedule.streets` JSON (for storage / hashing)
    pub streets_json: String,
    pub csrf_token: Option<String>,
    pub ajax_url: String,
    /// `DisconSchedule.showCurOutage`
    pub show_cur_outage: bool,
}

/// Find `DisconSchedule.<name> = <json>` in the page and parse the JSON value.
fn extract_js_value(html: &str, name: &str) -> Option<(Value, String)> {
    let marker = format!("DisconSchedule.{} = ", name);
    let start = html.find(&marker)? + marker.len();
    let mut stream = serde_json::Deserializer::from_str(&html[start..]).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    let consumed = stream.byte_offset();
    Some((value, html[start..start + consumed].to_string()))
}

fn extract_meta(html: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r#"<meta\s+name="{}"\s+content="([^"]+)""#,
        regex::escape(name)
    ))
    .ok()?;
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Convert DTEK `fact` JSON into per-group schedules.
pub fn fact_to_schedules(fact: &Value, names: &BTreeMap<String, String>) -> ScheduleSnapshot {
    let fact_update = fact
        .get("update")
        .and_then(|v| v.as_str())
        .unwrap_or("Невідомо")
        .to_string();
    let fetched_at = Utc::now();
    let mut schedules: HashMap<String, ScheduleData> = HashMap::new();

    // `data` is an object keyed by day timestamp; PHP encodes an empty one as `[]`.
    if let Some(days) = fact.get("data").and_then(|d| d.as_object()) {
        for (ts_str, day) in days {
            let Ok(ts) = ts_str.parse::<i64>() else {
                warn!("Skipping fact day with bad timestamp {:?}", ts_str);
                continue;
            };
            let Some(groups_obj) = day.as_object() else {
                continue;
            };
            for (group, hours) in groups_obj {
                let entry = schedules
                    .entry(group.clone())
                    .or_insert_with(|| ScheduleData {
                        address: None,
                        group: group.clone(),
                        group_name: groups::display_name(group, names),
                        update_time: fact_update.clone(),
                        fetched_at,
                        schedules: HashMap::new(),
                    });
                let day_schedule = DaySchedule::from_fact(ts, hours);
                entry
                    .schedules
                    .insert(day_schedule.date.clone(), day_schedule);
            }
        }
    }

    ScheduleSnapshot {
        fact_update,
        schedules,
        group_names: names.clone(),
    }
}

/// Group names from `preset.sch_names`.
pub fn preset_group_names(preset: &Value) -> BTreeMap<String, String> {
    preset
        .get("sch_names")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse the shutdowns page.
pub fn parse_page(html: &str) -> Result<PageData> {
    let (fact, _) = extract_js_value(html, "fact")
        .ok_or_else(|| anyhow!("DisconSchedule.fact not found in HTML"))?;
    let names = extract_js_value(html, "preset")
        .map(|(p, _)| preset_group_names(&p))
        .unwrap_or_default();
    let (streets_value, streets_json) = extract_js_value(html, "streets")
        .ok_or_else(|| anyhow!("DisconSchedule.streets not found in HTML"))?;
    let streets: BTreeMap<String, Vec<String>> =
        serde_json::from_value(streets_value).context("Failed to parse streets data")?;
    let show_cur_outage = extract_js_value(html, "showCurOutage")
        .and_then(|(v, _)| v.as_bool())
        .unwrap_or(true);

    Ok(PageData {
        snapshot: fact_to_schedules(&fact, &names),
        streets,
        streets_json,
        csrf_token: extract_meta(html, "csrf-token"),
        ajax_url: extract_meta(html, "ajaxUrl").unwrap_or_else(|| "/ua/ajax".to_string()),
        show_cur_outage,
    })
}

/// Detect which curl variant is available
fn detect_curl() -> (&'static str, &'static str) {
    let variants = [
        (
            "/usr/local/bin/curl_chrome116",
            "curl-impersonate (Chrome 116)",
        ),
        (
            "/usr/local/bin/curl_chrome120",
            "curl-impersonate (Chrome 120)",
        ),
        ("/usr/bin/curl-impersonate-chrome", "curl-impersonate"),
    ];
    for (path, name) in variants {
        if std::path::Path::new(path).exists() {
            return (path, name);
        }
    }
    ("curl", "standard curl")
}

/// Error returned when an AJAX answer is not JSON (blocked / session expired).
#[derive(Debug)]
pub struct SessionExpired(pub String);

impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DTEK session expired or blocked: {}", self.0)
    }
}

impl std::error::Error for SessionExpired {}

/// A browsing session with the DTEK site (cookies + CSRF token).
pub struct DtekSession {
    cookie_jar: PathBuf,
    csrf_token: Option<String>,
    ajax_url: String,
    established_at: Option<Instant>,
    curl: &'static str,
}

impl Default for DtekSession {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DtekSession {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cookie_jar);
    }
}

impl DtekSession {
    pub fn new() -> Self {
        let n = JAR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cookie_jar =
            std::env::temp_dir().join(format!("dtek_cookies_{}_{}.txt", std::process::id(), n));
        Self {
            cookie_jar,
            csrf_token: None,
            ajax_url: "/ua/ajax".to_string(),
            established_at: None,
            curl: detect_curl().0,
        }
    }

    /// Whether AJAX calls can be made without loading the page first.
    pub fn is_established(&self) -> bool {
        self.csrf_token.is_some()
            && self
                .established_at
                .is_some_and(|t| t.elapsed() < SESSION_MAX_AGE)
    }

    fn jar(&self) -> &str {
        self.cookie_jar.to_str().unwrap_or("dtek_cookies.txt")
    }

    fn reset_cookies(&mut self) {
        let _ = std::fs::remove_file(&self.cookie_jar);
        self.csrf_token = None;
        self.established_at = None;
    }

    fn fetch_html_curl(&mut self) -> Result<String> {
        let url = format!("{}{}", BASE_URL, SHUTDOWNS_PATH);
        info!("Fetching DTEK page via {}", detect_curl().1);

        for attempt in 0..MAX_PAGE_ATTEMPTS {
            if attempt > 0 {
                let delay = (attempt as u64 * 2).min(10) + (std::process::id() % 3) as u64;
                debug!(
                    "Retrying page fetch in {}s (attempt {})",
                    delay,
                    attempt + 1
                );
                std::thread::sleep(Duration::from_secs(delay));
            }

            if !self.cookie_jar.exists() {
                // Warmup request to obtain Incapsula cookies
                let _ = Command::new(self.curl)
                    .args(["-s", "-I", "-L", "--max-time", CURL_TIMEOUT_SECS])
                    .arg(&url)
                    .args(["-c", self.jar()])
                    .output();
                std::thread::sleep(Duration::from_secs(2));
            }

            let output = Command::new(self.curl)
                .args(["-s", "-L", "--compressed", "--max-time", CURL_TIMEOUT_SECS])
                .arg(&url)
                .args(["-b", self.jar(), "-c", self.jar()])
                .args(["-H", "Accept-Language: uk-UA,uk;q=0.9,en-US;q=0.8,en;q=0.7"])
                .output()
                .context("Failed to execute curl (is curl installed?)")?;

            if !output.status.success() {
                warn!(
                    "curl error (attempt {}): {}",
                    attempt + 1,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                self.reset_cookies();
                continue;
            }

            let html = String::from_utf8_lossy(&output.stdout).to_string();
            if html.len() >= MIN_VALID_SIZE && html.contains("DisconSchedule.fact") {
                info!("DTEK page fetched: {} bytes", html.len());
                return Ok(html);
            }

            warn!(
                "DTEK page attempt {}/{}: {} bytes (blocked?)",
                attempt + 1,
                MAX_PAGE_ATTEMPTS,
                html.len()
            );
            if attempt % 2 == 1 {
                self.reset_cookies();
            }
        }

        Err(anyhow!(
            "Failed to fetch DTEK page after {} attempts (Incapsula blocking?)",
            MAX_PAGE_ATTEMPTS
        ))
    }

    #[cfg(feature = "browser")]
    fn fetch_html_browser(&self) -> Result<String> {
        use headless_chrome::{Browser, LaunchOptions};
        let url = format!("{}{}", BASE_URL, SHUTDOWNS_PATH);
        for attempt in 0..3 {
            let browser = Browser::new(LaunchOptions {
                headless: true,
                window_size: Some((1920, 1080)),
                enable_gpu: false,
                sandbox: false,
                ..Default::default()
            })
            .context("Failed to launch Chrome")?;
            let tab = browser.new_tab().context("Failed to create tab")?;
            tab.navigate_to(&url).context("Failed to navigate")?;
            std::thread::sleep(Duration::from_secs(7));
            let html = tab.get_content().context("Failed to get content")?;
            if html.len() >= MIN_VALID_SIZE && html.contains("DisconSchedule.fact") {
                return Ok(html);
            }
            warn!("Chrome attempt {}: {} bytes", attempt + 1, html.len());
        }
        Err(anyhow!("Failed after 3 browser attempts"))
    }

    fn fetch_html(&mut self) -> Result<String> {
        match self.fetch_html_curl() {
            Ok(html) => Ok(html),
            #[cfg(feature = "browser")]
            Err(e) => {
                warn!("curl failed ({}), falling back to headless Chrome", e);
                // Browser cookies are not shared with curl, so AJAX still needs curl later.
                self.fetch_html_browser()
            }
            #[cfg(not(feature = "browser"))]
            Err(e) => Err(e),
        }
    }

    /// Load the shutdowns page (refreshes cookies and the CSRF token).
    pub fn load_page(&mut self) -> Result<PageData> {
        let html = self.fetch_html()?;
        let page = parse_page(&html)?;
        self.csrf_token = page.csrf_token.clone();
        self.ajax_url = page.ajax_url.clone();
        self.established_at = Some(Instant::now());
        Ok(page)
    }

    /// Raw AJAX POST. Fails with [`SessionExpired`] when the answer is not JSON.
    fn ajax_once(&self, params: &[(&str, &str)]) -> Result<Value> {
        let csrf = self
            .csrf_token
            .as_deref()
            .ok_or_else(|| SessionExpired("no CSRF token".into()))?;
        let url = if self.ajax_url.starts_with("http") {
            self.ajax_url.clone()
        } else {
            format!("{}{}", BASE_URL, self.ajax_url)
        };

        let mut cmd = Command::new(self.curl);
        cmd.args([
            "-s",
            "--compressed",
            "--max-time",
            CURL_TIMEOUT_SECS,
            "-X",
            "POST",
        ])
        .arg(&url)
        .args(["-b", self.jar(), "-c", self.jar()])
        .args(["-H", "X-Requested-With: XMLHttpRequest"])
        .args(["-H", &format!("X-CSRF-Token: {}", csrf)])
        .args([
            "-H",
            "Accept: application/json, text/javascript, */*; q=0.01",
        ])
        .args(["-H", &format!("Origin: {}", BASE_URL)])
        .args(["-H", &format!("Referer: {}{}", BASE_URL, SHUTDOWNS_PATH)])
        .args(["-H", "Accept-Language: uk-UA,uk;q=0.9"]);
        for (k, v) in params {
            cmd.arg("--data-urlencode").arg(format!("{}={}", k, v));
        }

        let output = cmd.output().context("Failed to execute curl")?;
        if !output.status.success() {
            bail!(
                "curl AJAX error: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let body = String::from_utf8_lossy(&output.stdout);
        serde_json::from_str::<Value>(&body).map_err(|_| {
            let snippet: String = body.chars().take(120).collect();
            SessionExpired(format!(
                "non-JSON answer ({} bytes): {}",
                body.len(),
                snippet
            ))
            .into()
        })
    }

    /// AJAX call that (re)establishes the session when needed and retries once.
    pub fn ajax(&mut self, params: &[(&str, &str)]) -> Result<Value> {
        if !self.is_established() {
            self.load_page()?;
        }
        match self.ajax_once(params) {
            Ok(v) => Ok(v),
            Err(e) if e.downcast_ref::<SessionExpired>().is_some() => {
                warn!("{}; re-establishing session", e);
                self.reset_cookies();
                self.load_page()?;
                self.ajax_once(params)
            }
            Err(e) => Err(e),
        }
    }

    /// Houses (with groups and outage info) of a street.
    /// For settlements without streets pass an empty `street`.
    pub fn get_home_num(&mut self, city: &str, street: &str) -> Result<StreetHouses> {
        let answer = self.ajax(&[
            ("method", "getHomeNum"),
            ("data[0][name]", "city"),
            ("data[0][value]", city),
            ("data[1][name]", "street"),
            ("data[1][value]", street),
            ("data[2][name]", "house_num"),
            ("data[2][value]", ""),
        ])?;
        if answer.get("result").and_then(|r| r.as_bool()) != Some(true) {
            bail!("DTEK не знайшов адресу: {}, {}", city, street);
        }
        Ok(StreetHouses::from_answer(
            city,
            street,
            &answer,
            Utc::now().timestamp(),
        ))
    }

    /// Cheap check whether the schedule changed since `last_update`.
    /// Returns the new snapshot when DTEK has newer data.
    pub fn check_update(&mut self, last_update: &str) -> Result<Option<ScheduleSnapshot>> {
        let answer = self.ajax(&[("method", "checkDisconUpdate"), ("update", last_update)])?;
        if answer.get("result").and_then(|r| r.as_bool()) != Some(true) {
            return Ok(None);
        }
        let Some(fact) = answer.get("fact") else {
            return Ok(None);
        };
        let names = answer
            .get("preset")
            .map(preset_group_names)
            .unwrap_or_default();
        Ok(Some(fact_to_schedules(fact, &names)))
    }

    /// Text shown for houses served by ЦЕК (HTML stripped).
    pub fn get_cek_text(&mut self) -> Result<String> {
        let answer = self.ajax(&[("method", "getCekText")])?;
        Ok(answer
            .get("cekText")
            .and_then(|v| v.as_str())
            .map(strip_html)
            .unwrap_or_default())
    }
}

/// Simple FNV-1a hash rendered as hex (catalog versioning).
pub fn content_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

// ═══════════════════════════════════════════════════════════════════════════
// Backwards compatible one-shot parser (used by the CLI)
// ═══════════════════════════════════════════════════════════════════════════

/// One-shot parser. Each call loads the page once and caches it in the instance.
#[derive(Default)]
pub struct DTEKParser {
    session: DtekSession,
    page: Option<PageData>,
}

impl DTEKParser {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }

    fn page(&mut self) -> Result<&PageData> {
        if self.page.is_none() {
            self.page = Some(self.session.load_page()?);
        }
        Ok(self.page.as_ref().expect("page loaded"))
    }

    /// All groups present in the current schedule, naturally sorted.
    pub fn list_groups(&mut self) -> Result<Vec<String>> {
        let mut groups: Vec<String> = self.page()?.snapshot.schedules.keys().cloned().collect();
        groups::sort_groups(&mut groups);
        Ok(groups)
    }

    /// Schedules for all groups (single HTTP request).
    pub fn get_all_schedules(&mut self) -> Result<HashMap<String, ScheduleData>> {
        Ok(self.page()?.snapshot.schedules.clone())
    }

    /// Schedule for one group.
    pub fn get_group_schedule(&mut self, group: &str) -> Result<ScheduleData> {
        self.page()?
            .snapshot
            .schedules
            .get(group)
            .cloned()
            .ok_or_else(|| anyhow!("Group '{}' not found in schedule data", group))
    }

    pub fn list_cities(&mut self) -> Result<Vec<String>> {
        Ok(self.page()?.streets.keys().cloned().collect())
    }

    pub fn list_streets(&mut self, city: &str) -> Result<Vec<String>> {
        let mut streets = self
            .page()?
            .streets
            .get(city)
            .cloned()
            .ok_or_else(|| anyhow!("Місто '{}' не знайдено", city))?;
        streets.sort();
        Ok(streets)
    }

    /// Houses of a street with groups and outage info.
    pub fn get_street_houses(&mut self, city: &str, street: &str) -> Result<StreetHouses> {
        self.page()?;
        self.session.get_home_num(city, street)
    }

    /// Group of an address (first group if the house has several).
    pub fn find_address_group(
        &mut self,
        city: &str,
        street: &str,
        house_num: &str,
    ) -> Result<String> {
        let houses = self.get_street_houses(city, street)?;
        let key = houses
            .find_house(house_num)
            .ok_or_else(|| anyhow!("Будинок '{}' не знайдено", house_num))?;
        houses.houses[key]
            .groups
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("Група не знайдена для будинку {}", house_num))
    }

    /// Schedule for an address.
    pub fn get_outage_info(
        &mut self,
        city: &str,
        street: &str,
        house_num: &str,
    ) -> Result<ScheduleData> {
        let group = self.find_address_group(city, street, house_num)?;
        let mut schedule = self.get_group_schedule(&group)?;
        schedule.address = Some(format!("{}, {}, {}", city, street, house_num));
        Ok(schedule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><head>
<meta name="ajaxUrl" content="/ua/ajax" />
<meta name="csrf-token" content="tok123==">
</head><body><script>
DisconSchedule.streets = {"м. Дніпро":["вул. Конотопська","просп. Дмитра Яворницького"],"с. Дачне":["вул. Шкільна {не дужка}"]}
DisconSchedule.preset = {"sch_names":{"GPV1.1":"Черга 1.1","GPV14.1":"Черга 14.1","GPV1001.1":"ЦЕК 1.1"},"data":{}}
DisconSchedule.showCurOutage = true
DisconSchedule.fact = {"data":{"1795989600":{"GPV1.1":{"1":"yes","2":"no","3":"first"},"GPV14.1":{"1":"no"}},"1796076000":{"GPV1.1":{"1":"maybe"}}},"update":"29.11.2026 21:03","today":1795989600}
</script></body></html>"#;

    #[test]
    fn parses_page() {
        let page = parse_page(PAGE).unwrap();
        assert_eq!(page.csrf_token.as_deref(), Some("tok123=="));
        assert_eq!(page.ajax_url, "/ua/ajax");
        assert!(page.show_cur_outage);
        assert_eq!(page.streets["с. Дачне"], vec!["вул. Шкільна {не дужка}"]);
        let snap = &page.snapshot;
        assert_eq!(snap.fact_update, "29.11.2026 21:03");
        assert_eq!(snap.schedules.len(), 2);
        let g = &snap.schedules["GPV1.1"];
        assert_eq!(g.group_name, "Черга 1.1");
        assert_eq!(g.schedules.len(), 2);
        let today = &g.schedules["2026-11-30"];
        assert_eq!(today.day_of_week, "Понеділок");
        assert_eq!(today.hours[1].status, crate::model::OutageStatus::No);
        assert_eq!(snap.group_names["GPV1001.1"], "ЦЕК 1.1");
        assert!(page.streets_json.starts_with('{') && page.streets_json.ends_with('}'));
    }

    #[test]
    fn empty_fact_data_array() {
        let fact = serde_json::json!({"data": [], "update": "x"});
        let snap = fact_to_schedules(&fact, &BTreeMap::new());
        assert!(snap.schedules.is_empty());
        assert_eq!(snap.fact_update, "x");
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(content_hash("abc"), content_hash("abc"));
        assert_ne!(content_hash("abc"), content_hash("abd"));
    }
}
