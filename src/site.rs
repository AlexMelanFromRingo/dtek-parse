//! DTEK website client.
//!
//! The site is protected by Imperva (Incapsula). Since December 2026 it classifies
//! clients by their TLS/HTTP2 fingerprint: plain `curl` gets `403`, a client with a
//! Chrome fingerprint passes (first request: a small challenge + `incap_ses` cookie,
//! then the real page). All requests therefore go through curl-impersonate when it is
//! available (see [`detect_curl`]), sharing one cookie jar per [`DtekSession`].
//!
//! Since late December 2026 the shutdown sites (and ua.energy) also refuse foreign /
//! datacenter IPs. Requests can therefore go through a proxy with a Ukrainian IP:
//! `DTEK_PROXY` lists routes tried in order (see [`Route`]); the first route that
//! loads the page is kept for the session's AJAX calls.
//!
//! When the page cannot be loaded the session backs off exponentially (see
//! [`Backoff`]): until the pause ends every call fails fast with [`SiteUnavailable`]
//! without touching the network, so a blocked or down site is not hammered.
//!
//! Everything here is blocking; async callers should use `tokio::task::spawn_blocking`.

use crate::address::{StreetHouses, strip_html};
use crate::groups;
use crate::model::{DaySchedule, ScheduleData};
use crate::proxy_pool::ProxyPool;
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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
/// Page fetch attempts per load (the challenge flow needs two)
const MAX_PAGE_ATTEMPTS: usize = 4;
/// Pool proxies tried per page load before falling back to the next routes
const POOL_TRIES_PER_LOAD: usize = 8;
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

/// The curl binary used for all requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlBinary {
    /// Path (or bare name resolved via `PATH`)
    pub path: PathBuf,
    /// Human readable description for logs / diagnostics
    pub description: String,
    /// Whether it sends a browser TLS/HTTP2 fingerprint
    pub impersonate: bool,
}

/// Newest `curl_chrome<N>` wrapper (from curl-impersonate) in `dirs`.
/// Platform variants such as `curl_chrome131_android` are ignored.
pub fn find_impersonate_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(u32, PathBuf)> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(version) = name
                .to_str()
                .and_then(|n| n.strip_prefix("curl_chrome"))
                .and_then(|v| v.parse::<u32>().ok())
            else {
                continue;
            };
            if best.as_ref().is_none_or(|(v, _)| version > *v) {
                best = Some((version, entry.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Pick the curl binary: `DTEK_CURL`, else the newest curl-impersonate Chrome wrapper
/// in `./curl-impersonate` (next to the executable or in the working directory),
/// `/usr/local/bin`, `/usr/bin`, `/opt/curl-impersonate`; else plain `curl`
/// (which the site currently blocks).
pub fn detect_curl() -> CurlBinary {
    static DETECTED: std::sync::OnceLock<CurlBinary> = std::sync::OnceLock::new();
    DETECTED
        .get_or_init(|| {
            if let Some(custom) = std::env::var_os("DTEK_CURL").filter(|v| !v.is_empty()) {
                let path = PathBuf::from(custom);
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                return CurlBinary {
                    impersonate: name.contains("chrome") || name.contains("impersonate"),
                    description: format!("DTEK_CURL={}", path.display()),
                    path,
                };
            }
            let mut dirs = Vec::new();
            if let Some(exe_dir) = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent().map(Path::to_path_buf))
            {
                dirs.push(exe_dir.join("curl-impersonate"));
            }
            if let Ok(cwd) = std::env::current_dir() {
                dirs.push(cwd.join("curl-impersonate"));
            }
            for d in ["/usr/local/bin", "/usr/bin", "/opt/curl-impersonate"] {
                dirs.push(PathBuf::from(d));
            }
            if let Some(path) = find_impersonate_in(&dirs) {
                return CurlBinary {
                    description: format!("curl-impersonate ({})", path.display()),
                    path,
                    impersonate: true,
                };
            }
            let legacy = PathBuf::from("/usr/bin/curl-impersonate-chrome");
            if legacy.exists() {
                return CurlBinary {
                    description: "curl-impersonate (legacy)".into(),
                    path: legacy,
                    impersonate: true,
                };
            }
            warn!(
                "curl-impersonate not found: plain curl is blocked by the DTEK site (set DTEK_CURL)"
            );
            CurlBinary {
                path: PathBuf::from("curl"),
                description: "standard curl".into(),
                impersonate: false,
            }
        })
        .clone()
}

/// Network route for requests to the site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// No proxy (curl defaults)
    Direct,
    /// Proxy URL as curl understands it: `socks5h://host:port`, `http://user:pass@host:port`, …
    Proxy(String),
    /// The best proxies of the self-refreshing free proxy pool (see [`crate::proxy_pool`])
    Pool,
}

impl Route {
    /// Routes from `DTEK_PROXY`: proxy URLs separated by commas or whitespace, tried in
    /// order; `direct` (or `none`) is the route without a proxy, `pool` the free proxy
    /// pool. Unset = direct only.
    pub fn parse_list(spec: &str) -> Vec<Route> {
        let routes: Vec<Route> = spec
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| match s.to_ascii_lowercase().as_str() {
                "direct" | "none" | "-" => Route::Direct,
                "pool" | "auto" | "free" => Route::Pool,
                _ => Route::Proxy(s.to_string()),
            })
            .collect();
        if routes.is_empty() {
            vec![Route::Direct]
        } else {
            routes
        }
    }

    /// Routes configured in the environment.
    pub fn from_env() -> Vec<Route> {
        Self::parse_list(&std::env::var("DTEK_PROXY").unwrap_or_default())
    }

    /// Display form with credentials masked: `http://***@host:port`.
    pub fn display(&self) -> String {
        match self {
            Route::Direct => "напряму".to_string(),
            Route::Pool => "пул безкоштовних проксі".to_string(),
            Route::Proxy(url) => match (url.find("://"), url.rfind('@')) {
                (Some(scheme_end), Some(at)) if at > scheme_end => {
                    format!("проксі {}***{}", &url[..scheme_end + 3], &url[at..])
                }
                _ => format!("проксі {}", url),
            },
        }
    }

    /// Extra curl arguments for this route.
    fn curl_args(&self) -> Vec<String> {
        match self {
            Route::Direct | Route::Pool => vec![],
            // Free proxies are often dead or stalled: fail fast and try the next one
            Route::Proxy(url) => vec![
                "--proxy".into(),
                url.clone(),
                "--connect-timeout".into(),
                "6".into(),
                "--max-time".into(),
                "20".into(),
            ],
        }
    }
}

/// Exponential pause after failed page loads: 2, 4, 8, … minutes, capped.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    failures: u32,
    until: Option<Instant>,
}

impl Backoff {
    /// First pause
    pub const BASE: Duration = Duration::from_secs(2 * 60);
    /// Longest pause
    pub const MAX: Duration = Duration::from_secs(60 * 60);

    /// Register a failed load at `now`; returns the pause before the next try.
    pub fn record_failure(&mut self, now: Instant) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let factor = 1u32 << (self.failures - 1).min(10);
        let delay = Self::BASE.saturating_mul(factor).min(Self::MAX);
        self.until = Some(now + delay);
        delay
    }

    /// A successful load resets the pause.
    pub fn record_success(&mut self) {
        *self = Self::default();
    }

    /// Remaining pause at `now`, if any.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// Consecutive failures so far.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

/// Returned while the session pauses after failed page loads (no request was made).
#[derive(Debug)]
pub struct SiteUnavailable {
    /// Time left until the next attempt
    pub retry_in: Duration,
}

impl std::fmt::Display for SiteUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "сайт ДТЕК зараз недоступний (блокування або технічні роботи), наступна спроба через {} хв",
            self.retry_in.as_secs().div_ceil(60).max(1)
        )
    }
}

impl std::error::Error for SiteUnavailable {}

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
    curl: CurlBinary,
    backoff: Backoff,
    /// Configured routes, tried in order (`Route::Pool` expands to pool proxies)
    routes: Vec<Route>,
    /// The concrete route in use (never `Route::Pool`)
    active: Route,
    /// `active` loaded the page last time: try it first
    pinned: bool,
    pool: ProxyPool,
}

/// A request through a proxy failed at the network level (proxy dead or overloaded).
#[derive(Debug)]
pub struct ProxyFailed(pub String);

impl std::fmt::Display for ProxyFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "проксі не відповідає: {}", self.0)
    }
}

impl std::error::Error for ProxyFailed {}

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
            curl: detect_curl(),
            backoff: Backoff::default(),
            routes: Route::from_env(),
            active: Route::Direct,
            pinned: false,
            pool: ProxyPool::from_env(),
        }
    }

    /// Session that uses exactly these routes (diagnostics, tests).
    pub fn with_routes(routes: Vec<Route>) -> Self {
        let mut s = Self::new();
        if !routes.is_empty() {
            s.routes = routes;
        }
        s
    }

    /// The route currently in use.
    pub fn route(&self) -> &Route {
        &self.active
    }

    /// Route in use plus pool state, for logs and `/status`.
    pub fn route_summary(&self) -> String {
        let mut s = if self.pinned {
            self.active.display()
        } else {
            "маршрут не визначено".to_string()
        };
        if self.routes.contains(&Route::Pool) {
            s.push_str(&format!(" · пул: {}", self.pool.summary()));
        }
        s
    }

    /// Concrete routes for the next page load: the working one first, then the
    /// configured order with the pool expanded to its best proxies.
    fn candidate_routes(&mut self) -> Vec<Route> {
        let mut out = Vec::new();
        if self.pinned {
            out.push(self.active.clone());
        }
        for r in self.routes.clone() {
            match r {
                Route::Pool => {
                    if self.pool.needs_refresh(Instant::now()) {
                        self.pool.refresh();
                    }
                    out.extend(
                        self.pool
                            .best(POOL_TRIES_PER_LOAD)
                            .into_iter()
                            .map(Route::Proxy),
                    );
                }
                other => out.push(other),
            }
        }
        let mut seen: Vec<Route> = Vec::new();
        out.retain(|r| {
            let new = !seen.contains(r);
            seen.push(r.clone());
            new
        });
        out
    }

    fn record_route(&mut self, route: &Route, ok: bool) {
        if let Route::Proxy(url) = route {
            if ok {
                self.pool.record_ok(url);
            } else {
                self.pool.record_fail(url);
            }
        }
    }

    /// The curl binary this session uses.
    pub fn curl(&self) -> &CurlBinary {
        &self.curl
    }

    /// Unix time until which the session pauses after failed loads (None = available).
    pub fn unavailable_until(&self) -> Option<i64> {
        self.backoff
            .remaining(Instant::now())
            .map(|d| Utc::now().timestamp() + d.as_secs() as i64)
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

    /// Try the routes in turn (the working one first); keep the one that works.
    fn fetch_html_curl(&mut self) -> Result<String> {
        let candidates = self.candidate_routes();
        if candidates.is_empty() {
            bail!("немає жодного маршруту до сайту (пул проксі порожній)");
        }
        // The challenge flow needs two requests, so give each route at least two.
        let attempts = (MAX_PAGE_ATTEMPTS / candidates.len()).max(2);
        let mut errors = Vec::new();
        for route in candidates {
            if route != self.active {
                // Imperva cookies belong to the IP they were issued to
                self.reset_cookies();
                self.active = route.clone();
            }
            match self.fetch_html_route(attempts) {
                Ok(html) => {
                    self.record_route(&route, true);
                    self.pinned = true;
                    return Ok(html);
                }
                Err(e) => {
                    self.record_route(&route, false);
                    self.pinned = false;
                    errors.push(format!("{}: {}", route.display(), e));
                }
            }
        }
        if self.routes.contains(&Route::Pool) {
            self.pool.mark_stale();
        }
        let total = errors.len();
        let shown: Vec<String> = errors.into_iter().rev().take(3).collect();
        Err(anyhow!(
            "усі маршрути ({}) не спрацювали; останні: {}",
            total,
            shown.join("; ")
        ))
    }

    fn fetch_html_route(&mut self, attempts: usize) -> Result<String> {
        let url = format!("{}{}", BASE_URL, SHUTDOWNS_PATH);
        let route_args = self.route().curl_args();
        info!(
            "Fetching DTEK page via {}, {}",
            self.curl.description,
            self.route().display()
        );

        for attempt in 0..attempts {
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
                let _ = Command::new(&self.curl.path)
                    .args(["-s", "-I", "-L", "--max-time", CURL_TIMEOUT_SECS])
                    .args(&route_args)
                    .arg(&url)
                    .args(["-c", self.jar()])
                    .output();
                std::thread::sleep(Duration::from_secs(2));
            }

            let output = Command::new(&self.curl.path)
                .args(["-s", "-L", "--compressed", "--max-time", CURL_TIMEOUT_SECS])
                .args(&route_args)
                .arg(&url)
                .args(["-b", self.jar(), "-c", self.jar()])
                .args(["-H", "Accept-Language: uk-UA,uk;q=0.9,en-US;q=0.8,en;q=0.7"])
                .output()
                .context("Failed to execute curl (is curl installed?)")?;

            if !output.status.success() {
                let code = output.status.code().unwrap_or(-1);
                warn!(
                    "curl error {} (attempt {}): {}",
                    code,
                    attempt + 1,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                self.reset_cookies();
                // A proxy that fails at the network level is skipped without retries
                // (dead free proxies time out, refuse or reset connections).
                if matches!(self.route(), Route::Proxy(_)) {
                    bail!("проксі недоступний (curl {})", code);
                }
                continue;
            }

            let html = String::from_utf8_lossy(&output.stdout).to_string();
            if matches!(self.route(), Route::Proxy(_)) && html.contains("Request unsuccessful") {
                self.reset_cookies();
                bail!("IP проксі заблоковано сайтом");
            }
            if html.len() >= MIN_VALID_SIZE && html.contains("DisconSchedule.fact") {
                info!(
                    "DTEK page fetched: {} bytes ({})",
                    html.len(),
                    self.route().display()
                );
                return Ok(html);
            }

            warn!(
                "DTEK page attempt {}/{} ({}): {} bytes (blocked?)",
                attempt + 1,
                attempts,
                self.route().display(),
                html.len()
            );
            if attempt % 2 == 1 {
                self.reset_cookies();
            }
        }

        Err(anyhow!(
            "Failed to fetch DTEK page after {} attempts (Incapsula blocking?)",
            attempts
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
    /// Fails fast with [`SiteUnavailable`] while pausing after earlier failures.
    pub fn load_page(&mut self) -> Result<PageData> {
        if let Some(retry_in) = self.backoff.remaining(Instant::now()) {
            return Err(SiteUnavailable { retry_in }.into());
        }
        match self.fetch_html().and_then(|html| parse_page(&html)) {
            Ok(page) => {
                if self.backoff.failures() > 0 {
                    info!(
                        "DTEK site reachable again after {} failed loads",
                        self.backoff.failures()
                    );
                }
                self.backoff.record_success();
                self.csrf_token = page.csrf_token.clone();
                self.ajax_url = page.ajax_url.clone();
                self.established_at = Some(Instant::now());
                Ok(page)
            }
            Err(e) => {
                self.reset_cookies();
                let pause = self.backoff.record_failure(Instant::now());
                warn!(
                    "DTEK page load failed ({}); pausing all requests for {} min (failure #{})",
                    e,
                    pause.as_secs() / 60,
                    self.backoff.failures()
                );
                Err(e)
            }
        }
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

        let mut cmd = Command::new(&self.curl.path);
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
        // after the defaults: for proxies the shorter timeouts must win
        cmd.args(self.route().curl_args());

        let output = cmd.output().context("Failed to execute curl")?;
        if !output.status.success() && matches!(self.route(), Route::Proxy(_)) {
            return Err(ProxyFailed(format!(
                "{} (curl {})",
                self.route().display(),
                output.status.code().unwrap_or(-1)
            ))
            .into());
        }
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
            Err(e) if e.downcast_ref::<ProxyFailed>().is_some() => {
                warn!("{}; switching route", e);
                let route = self.active.clone();
                self.record_route(&route, false);
                self.pinned = false;
                self.reset_cookies();
                self.load_page()?;
                self.ajax_once(params)
            }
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
    fn backoff_doubles_and_caps() {
        let t0 = Instant::now();
        let mut b = Backoff::default();
        assert!(b.remaining(t0).is_none());
        let delays: Vec<u64> = (0..8)
            .map(|_| b.record_failure(t0).as_secs() / 60)
            .collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert!(b.remaining(t0).is_some());
        assert!(b.remaining(t0 + Backoff::MAX).is_none());
        b.record_success();
        assert_eq!(b.failures(), 0);
        assert_eq!(b.record_failure(t0), Backoff::BASE);
    }

    #[test]
    fn paused_session_makes_no_requests() {
        let mut s = DtekSession::new();
        s.backoff.record_failure(Instant::now());
        let err = s.load_page().unwrap_err();
        assert!(err.downcast_ref::<SiteUnavailable>().is_some());
        let err = s.get_home_num("м. Дніпро", "вул. Конотопська").unwrap_err();
        assert!(err.downcast_ref::<SiteUnavailable>().is_some());
        assert!(s.unavailable_until().is_some());
        assert!(err.to_string().contains("наступна спроба через 2 хв"));
    }

    #[test]
    fn picks_newest_chrome_wrapper() {
        let dir = std::env::temp_dir().join(format!("dtek_ci_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "curl_chrome116",
            "curl_chrome154",
            "curl_chrome131_android",
            "curl_chrome99",
            "curl_firefox160",
            "curl-impersonate",
        ] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let found = find_impersonate_in(&[PathBuf::from("/nonexistent"), dir.clone()]).unwrap();
        assert_eq!(found.file_name().unwrap(), "curl_chrome154");
        assert!(find_impersonate_in(&[PathBuf::from("/nonexistent")]).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_routes() {
        assert_eq!(Route::parse_list(""), vec![Route::Direct]);
        assert_eq!(
            Route::parse_list(" socks5h://127.0.0.1:1080 , direct"),
            vec![
                Route::Proxy("socks5h://127.0.0.1:1080".into()),
                Route::Direct
            ]
        );
        assert_eq!(Route::parse_list("http://u:p@1.2.3.4:8080").len(), 1);
        assert_eq!(
            Route::parse_list("pool,socks5h://127.0.0.1:1080,direct"),
            vec![
                Route::Pool,
                Route::Proxy("socks5h://127.0.0.1:1080".into()),
                Route::Direct
            ]
        );
        assert_eq!(
            Route::Proxy("http://user:secret@1.2.3.4:8080".into()).display(),
            "проксі http://***@1.2.3.4:8080"
        );
        assert_eq!(
            Route::Proxy("socks5h://127.0.0.1:1080".into()).display(),
            "проксі socks5h://127.0.0.1:1080"
        );
        assert_eq!(Route::Direct.curl_args(), Vec::<String>::new());
        assert_eq!(
            Route::Proxy("socks5h://h:1".into()).curl_args()[..2],
            ["--proxy", "socks5h://h:1"]
        );
    }

    #[test]
    fn dead_proxy_falls_through_to_next_route() {
        // Nothing listens on port 1 of localhost: curl fails fast with code 7.
        let mut s = DtekSession::with_routes(vec![
            Route::Proxy("socks5h://127.0.0.1:1".into()),
            Route::Proxy("http://127.0.0.1:1".into()),
        ]);
        let started = Instant::now();
        let err = s.fetch_html_curl().unwrap_err().to_string();
        assert!(err.contains("проксі недоступний"), "{err}");
        assert!(
            err.contains("socks5h://127.0.0.1:1") && err.contains("http://127.0.0.1:1"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no slow retries on a dead proxy"
        );
        assert_eq!(s.active, Route::Proxy("http://127.0.0.1:1".into()));
        assert!(!s.pinned);
    }

    #[test]
    fn pool_expands_and_working_route_goes_first() {
        let mut s = DtekSession::with_routes(vec![
            Route::Pool,
            Route::Proxy("socks5h://127.0.0.1:1080".into()),
            Route::Direct,
        ]);
        s.pool = ProxyPool::with_entries(
            (1..=8)
                .map(|i| crate::proxy_pool::PoolEntry {
                    url: format!("socks5h://10.0.0.{i}:1080"),
                    latency_ms: i * 10,
                    ok: 0,
                    fail_streak: 0,
                    validated: false,
                })
                .collect(),
        );
        let c = s.candidate_routes();
        assert_eq!(c.len(), POOL_TRIES_PER_LOAD + 2);
        assert_eq!(c[0], Route::Proxy("socks5h://10.0.0.1:1080".into()));
        assert_eq!(c[c.len() - 1], Route::Direct);
        assert!(!c.contains(&Route::Pool));

        s.active = Route::Proxy("socks5h://10.0.0.3:1080".into());
        s.pinned = true;
        let c = s.candidate_routes();
        assert_eq!(c[0], Route::Proxy("socks5h://10.0.0.3:1080".into()));
        assert_eq!(c.iter().filter(|r| **r == c[0]).count(), 1, "no duplicates");
        assert!(
            s.route_summary().contains("пул: 8 живих з 8"),
            "{}",
            s.route_summary()
        );
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(content_hash("abc"), content_hash("abc"));
        assert_ne!(content_hash("abc"), content_hash("abd"));
    }
}
