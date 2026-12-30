//! Self-refreshing pool of free public proxies in a given country (Ukraine by default).
//!
//! The DTEK shutdown sites refuse foreign / datacenter IPs, so a bot hosted abroad
//! needs a Ukrainian egress. Free public proxies die within hours, so the pool:
//! - downloads candidate lists from public sources (`DTEK_PROXY_SOURCES`),
//! - probes every candidate with a tiny request to Cloudflare's trace endpoint
//!   (alive? exit country?),
//! - sends each survivor one request for the DTEK site's `robots.txt` (a few hundred
//!   bytes) to drop proxies whose IP Imperva blocks,
//! - ranks proxies by real results on the DTEK site ([`ProxyPool::record_ok`] /
//!   [`ProxyPool::record_fail`]) and latency, dropping ones that keep failing,
//! - refreshes every few hours, when few healthy proxies are left, or after a page
//!   load failed through all of them.
//!
//! Traffic through these proxies is HTTPS with certificate verification, so a proxy
//! can see which host is contacted but can neither read nor alter the data.

use regex::Regex;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Default public lists of Ukrainian proxies.
pub const DEFAULT_SOURCES: &[&str] = &[
    "https://cdn.jsdelivr.net/gh/proxifly/free-proxy-list@main/proxies/countries/UA/data.txt",
    "https://api.proxyscrape.com/v4/free-proxy-list/get?request=display_proxies&country=ua&protocol=http,socks4,socks5&proxy_format=protocolipport&format=text",
    "https://proxylist.geonode.com/api/proxy-list?country=UA&limit=200&page=1&sort_by=lastChecked&sort_type=desc",
];

/// Re-download and re-probe after this long
const REFRESH_EVERY: Duration = Duration::from_secs(3 * 3600);
/// ...or as soon as fewer healthy proxies are left
const MIN_HEALTHY: usize = 4;
/// Never refresh more often than this (list sites, probes)
const MIN_REFRESH_GAP: Duration = Duration::from_secs(10 * 60);
/// A proxy that failed this many times in a row is dropped
const MAX_FAIL_STREAK: u32 = 2;
/// Candidates probed per refresh / kept in the pool
const MAX_PROBES: usize = 250;
const MAX_KEEP: usize = 40;
/// Parallel probes (each is a short-lived curl process; the host has ~1 GB RAM)
const PROBE_WORKERS: usize = 24;
const PROBE_TIMEOUT_SECS: &str = "6";
const PROBE_URL: &str = "https://www.cloudflare.com/cdn-cgi/trace";
/// Tiny DTEK resource used to tell blocked proxy IPs apart
const VALIDATE_URL: &str = "https://www.dtek-dnem.com.ua/robots.txt";
const VALIDATE_WORKERS: usize = 8;

/// One proxy of the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEntry {
    /// curl proxy URL (`socks5h://ip:port`, `socks4://…`, `http://…`)
    pub url: String,
    /// Probe latency
    pub latency_ms: u32,
    /// Successful DTEK page loads through it
    pub ok: u32,
    /// Consecutive failures on the DTEK site
    pub fail_streak: u32,
    /// Passed the `robots.txt` check at the last refresh (not blocked by Imperva)
    pub validated: bool,
}

impl PoolEntry {
    fn healthy(&self) -> bool {
        self.fail_streak < MAX_FAIL_STREAK
    }
}

/// Result of the `robots.txt` check through a proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteCheck {
    /// The site answered normally (content or the usual JS challenge)
    Passed,
    /// Imperva refused the proxy's IP ("Request unsuccessful", 403)
    Blocked,
    /// No usable answer (timeout, reset): free proxies are flaky, so not conclusive
    Unknown,
}

/// Classify the answer to the `robots.txt` check.
pub fn classify_site_check(curl_ok: bool, status: u16, body: &str) -> SiteCheck {
    if !curl_ok {
        SiteCheck::Unknown
    } else if status == 403 || body.contains("Request unsuccessful") {
        SiteCheck::Blocked
    } else if (200..400).contains(&status) {
        SiteCheck::Passed
    } else {
        SiteCheck::Unknown
    }
}

/// Self-refreshing pool, see the module docs.
#[derive(Debug, Default)]
pub struct ProxyPool {
    sources: Vec<String>,
    country: String,
    entries: Vec<PoolEntry>,
    refreshed_at: Option<Instant>,
    last_attempt: Option<Instant>,
}

/// Normalize and validate one `scheme://ipv4:port` candidate.
fn candidate(scheme: &str, ip: &str, port: &str) -> Option<String> {
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        // remote DNS through SOCKS5
        "socks5" | "socks5h" => "socks5h",
        "socks4" => "socks4",
        "socks4a" => "socks4a",
        "http" => "http",
        "https" => "https",
        _ => return None,
    };
    let ok_ip = ip.split('.').count() == 4 && ip.split('.').all(|o| o.parse::<u8>().is_ok());
    let port: u16 = port.parse().ok().filter(|p| *p > 0)?;
    ok_ip.then(|| format!("{}://{}:{}", scheme, ip, port))
}

/// Extract proxy URLs from a list body (plain `scheme://ip:port` lines or the geonode
/// JSON API). Anything that does not look exactly like a proxy address is ignored.
pub fn parse_candidates(body: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)\b(https?|socks4a?|socks5h?)://(\d{1,3}(?:\.\d{1,3}){3}):(\d{1,5})\b")
            .unwrap()
    });
    let mut out = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body.trim()) {
        for item in json
            .get("data")
            .and_then(|d| d.as_array())
            .into_iter()
            .flatten()
        {
            let ip = item.get("ip").and_then(|v| v.as_str()).unwrap_or("");
            let port = match item.get("port") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Number(n)) => n.to_string(),
                _ => continue,
            };
            for proto in item
                .get("protocols")
                .and_then(|p| p.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(c) = proto.as_str().and_then(|p| candidate(p, ip, &port)) {
                    out.push(c);
                }
            }
        }
    } else {
        for cap in re.captures_iter(body) {
            if let Some(c) = candidate(&cap[1], &cap[2], &cap[3]) {
                out.push(c);
            }
        }
    }
    let mut seen = HashSet::new();
    out.retain(|u| seen.insert(u.clone()));
    out
}

/// `loc=UA` from Cloudflare's trace answer.
fn trace_country(body: &str) -> Option<&str> {
    body.lines()
        .find_map(|l| l.strip_prefix("loc="))
        .map(str::trim)
}

/// curl used for list downloads and probes: plain curl if present, else the session's.
fn probe_curl() -> PathBuf {
    static CURL: OnceLock<PathBuf> = OnceLock::new();
    CURL.get_or_init(|| {
        let plain = Command::new("curl")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if plain {
            PathBuf::from("curl")
        } else {
            crate::site::detect_curl().path
        }
    })
    .clone()
}

/// Probe one proxy: latency in ms when it is alive and exits in `country`.
fn probe(curl: &PathBuf, url: &str, country: &str) -> Option<u32> {
    let output = Command::new(curl)
        .args([
            "-s",
            "--max-time",
            PROBE_TIMEOUT_SECS,
            "--connect-timeout",
            "4",
        ])
        .args(["--proxy", url, "-w", "\n%{time_total}"])
        .arg(PROBE_URL)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let body = String::from_utf8_lossy(&output.stdout);
    let secs: f64 = body.lines().last()?.trim().parse().ok()?;
    trace_country(&body)
        .filter(|c| c.eq_ignore_ascii_case(country))
        .map(|_| (secs * 1000.0) as u32)
}

/// One `robots.txt` request through `url` with the browser-like client.
fn site_check(curl: &PathBuf, url: &str) -> SiteCheck {
    let Ok(output) = Command::new(curl)
        .args(["-s", "--max-time", "12", "--connect-timeout", "6"])
        .args(["--proxy", url, "-w", "\n%{http_code}"])
        .arg(VALIDATE_URL)
        .output()
    else {
        return SiteCheck::Unknown;
    };
    let body = String::from_utf8_lossy(&output.stdout);
    let status = body
        .lines()
        .last()
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0);
    classify_site_check(output.status.success(), status, &body)
}

/// Run `work` over `items` with `workers` threads; collect the `Some` results.
fn parallel<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> Option<R> + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<R>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    if let Some(r) = work(item) {
                        results.lock().unwrap_or_else(|p| p.into_inner()).push(r);
                    }
                }
            });
        }
    });
    results.into_inner().unwrap_or_else(|p| p.into_inner())
}

impl ProxyPool {
    /// Pool configured from `DTEK_PROXY_SOURCES` (comma separated URLs) and
    /// `DTEK_PROXY_COUNTRY` (default `UA`).
    pub fn from_env() -> Self {
        let sources: Vec<String> = std::env::var("DTEK_PROXY_SOURCES")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_SOURCES.iter().map(|s| s.to_string()).collect());
        let country = std::env::var("DTEK_PROXY_COUNTRY")
            .ok()
            .map(|c| c.trim().to_uppercase())
            .filter(|c| c.len() == 2)
            .unwrap_or_else(|| "UA".to_string());
        Self {
            sources,
            country,
            ..Default::default()
        }
    }

    /// Healthy proxies in the pool.
    pub fn healthy(&self) -> usize {
        self.entries.iter().filter(|e| e.healthy()).count()
    }

    /// Whether [`Self::refresh`] should run now.
    pub fn needs_refresh(&self, now: Instant) -> bool {
        let stale = self
            .refreshed_at
            .is_none_or(|t| now.duration_since(t) >= REFRESH_EVERY)
            || self.healthy() < MIN_HEALTHY;
        let allowed = self
            .last_attempt
            .is_none_or(|t| now.duration_since(t) >= MIN_REFRESH_GAP);
        stale && allowed
    }

    /// A whole page load failed through the pool: refresh at the next chance
    /// (still not more often than every `MIN_REFRESH_GAP`).
    pub fn mark_stale(&mut self) {
        self.refreshed_at = None;
    }

    /// Up to `n` healthy proxies, best first: proven on the DTEK site, then the ones
    /// that passed the site check, then fastest.
    pub fn best(&self, n: usize) -> Vec<String> {
        let mut healthy: Vec<&PoolEntry> = self.entries.iter().filter(|e| e.healthy()).collect();
        healthy.sort_by_key(|e| {
            (
                e.fail_streak,
                std::cmp::Reverse(e.ok.min(1)),
                !e.validated,
                e.latency_ms,
            )
        });
        healthy.into_iter().take(n).map(|e| e.url.clone()).collect()
    }

    /// The proxy loaded the DTEK page.
    pub fn record_ok(&mut self, url: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.url == url) {
            e.ok += 1;
            e.fail_streak = 0;
        }
    }

    /// The proxy failed on the DTEK site.
    pub fn record_fail(&mut self, url: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.url == url) {
            e.fail_streak += 1;
        }
    }

    /// Merge freshly checked proxies `(url, latency, passed site check)`, keeping the
    /// history of the ones already known.
    fn merge(&mut self, probed: Vec<(String, u32, bool)>) {
        let mut next: Vec<PoolEntry> = probed
            .into_iter()
            .map(|(url, latency_ms, validated)| {
                let old = self.entries.iter().find(|e| e.url == url);
                PoolEntry {
                    ok: old.map(|e| e.ok).unwrap_or(0),
                    // a fresh successful probe gives a failed proxy one more chance
                    fail_streak: old
                        .map(|e| e.fail_streak.min(MAX_FAIL_STREAK - 1))
                        .unwrap_or(0),
                    url,
                    latency_ms,
                    validated,
                }
            })
            .collect();
        next.sort_by_key(|e| (std::cmp::Reverse(e.ok.min(1)), !e.validated, e.latency_ms));
        next.truncate(MAX_KEEP);
        self.entries = next;
    }

    /// Download candidate lists and check them (blocking, up to about a minute).
    /// Returns the number of healthy proxies afterwards.
    pub fn refresh(&mut self) -> usize {
        let started = Instant::now();
        self.last_attempt = Some(started);
        let curl = probe_curl();

        let mut candidates = Vec::new();
        for src in &self.sources {
            match Command::new(&curl)
                .args(["-s", "-L", "--max-time", "25"])
                .arg(src)
                .output()
            {
                Ok(o) if o.status.success() => {
                    let found = parse_candidates(&String::from_utf8_lossy(&o.stdout));
                    info!(
                        "Proxy source {}: {} candidates",
                        short_source(src),
                        found.len()
                    );
                    candidates.extend(found);
                }
                Ok(o) => warn!(
                    "Proxy source {} failed: curl exit {:?}",
                    short_source(src),
                    o.status.code()
                ),
                Err(e) => warn!("Proxy source {} failed: {}", short_source(src), e),
            }
        }
        // Known good proxies first, so they are re-checked even when lists are long
        let mut seen = HashSet::new();
        let ordered: Vec<String> = self
            .best(MAX_KEEP)
            .into_iter()
            .chain(candidates)
            .filter(|u| seen.insert(u.clone()))
            .take(MAX_PROBES)
            .collect();
        if ordered.is_empty() {
            warn!("Proxy pool: no candidates (all sources failed?)");
            return self.healthy();
        }

        // 1. Alive, and exiting in the right country?
        let country = self.country.clone();
        let alive: Vec<(String, u32)> = parallel(&ordered, PROBE_WORKERS, |url| {
            probe(&curl, url, &country).map(|ms| (url.clone(), ms))
        });

        // 2. One tiny request to the DTEK site: drop the proxies Imperva blocks.
        //    Plain curl is refused by its fingerprint, so only a browser-like client can tell.
        let client = crate::site::detect_curl();
        let checked: Vec<(String, u32, SiteCheck)> =
            parallel(&alive, VALIDATE_WORKERS, |(url, ms)| {
                let verdict = if client.impersonate {
                    site_check(&client.path, url)
                } else {
                    SiteCheck::Unknown
                };
                Some((url.clone(), *ms, verdict))
            });
        let blocked = checked
            .iter()
            .filter(|(_, _, v)| *v == SiteCheck::Blocked)
            .count();
        let usable: Vec<(String, u32, bool)> = checked
            .into_iter()
            .filter(|(_, _, v)| *v != SiteCheck::Blocked)
            .map(|(u, ms, v)| (u, ms, v == SiteCheck::Passed))
            .collect();
        let passed = usable.iter().filter(|(_, _, v)| *v).count();
        if !usable.is_empty() {
            self.merge(usable);
            self.refreshed_at = Some(Instant::now());
        }
        info!(
            "Proxy pool refreshed in {}s: {} probed, {} alive in {}, {} blocked by the site, {} passed the site check, {} kept",
            started.elapsed().as_secs(),
            ordered.len(),
            alive.len(),
            self.country,
            blocked,
            passed,
            self.entries.len()
        );
        self.healthy()
    }

    /// "12 живих з 40"
    pub fn summary(&self) -> String {
        format!("{} живих з {}", self.healthy(), self.entries.len())
    }

    #[cfg(test)]
    pub(crate) fn with_entries(entries: Vec<PoolEntry>) -> Self {
        Self {
            entries,
            refreshed_at: Some(Instant::now()),
            country: "UA".into(),
            ..Default::default()
        }
    }
}

fn short_source(src: &str) -> &str {
    src.split("://")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap_or(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(url: &str, latency_ms: u32, ok: u32, fail_streak: u32) -> PoolEntry {
        PoolEntry {
            url: url.into(),
            latency_ms,
            ok,
            fail_streak,
            validated: false,
        }
    }

    #[test]
    fn parses_plain_lists() {
        let body = "socks5://94.45.85.252:1080\r\nhttp://176.105.220.74:3129\n# comment\n\
                    socks4://5.58.209.119:1080 \nsocks5://94.45.85.252:1080\n\
                    http://999.1.1.1:80\nftp://1.2.3.4:21\nsocks5://1.2.3.4:0\n\
                    http://1.2.3.4:80; rm -rf /\n";
        assert_eq!(
            parse_candidates(body),
            vec![
                "socks5h://94.45.85.252:1080",
                "http://176.105.220.74:3129",
                "socks4://5.58.209.119:1080",
                "http://1.2.3.4:80",
            ]
        );
    }

    #[test]
    fn parses_geonode_json() {
        let body = r#"{"data":[{"ip":"134.249.185.223","port":"41890","protocols":["http"]},
            {"ip":"194.44.116.121","port":1080,"protocols":["socks4","socks5"]},
            {"ip":"bad","port":"1","protocols":["http"]}],"total":3}"#;
        assert_eq!(
            parse_candidates(body),
            vec![
                "http://134.249.185.223:41890",
                "socks4://194.44.116.121:1080",
                "socks5h://194.44.116.121:1080"
            ]
        );
    }

    #[test]
    fn trace_parsing() {
        assert_eq!(
            trace_country("fl=1\nip=5.58.209.119\nloc=UA\ntls=TLSv1.3\n"),
            Some("UA")
        );
        assert_eq!(trace_country("nothing"), None);
    }

    #[test]
    fn site_check_classification() {
        assert_eq!(
            classify_site_check(true, 200, "User-agent: *"),
            SiteCheck::Passed
        );
        assert_eq!(
            classify_site_check(
                true,
                200,
                "<script src=\"/_Incapsula_Resource?SWJIYLWA=1\">"
            ),
            SiteCheck::Passed
        );
        assert_eq!(
            classify_site_check(
                true,
                403,
                "<iframe>Request unsuccessful. Incapsula incident ID"
            ),
            SiteCheck::Blocked
        );
        assert_eq!(
            classify_site_check(true, 200, "Request unsuccessful"),
            SiteCheck::Blocked
        );
        assert_eq!(classify_site_check(false, 0, ""), SiteCheck::Unknown);
        assert_eq!(
            classify_site_check(true, 502, "bad gateway"),
            SiteCheck::Unknown
        );
    }

    #[test]
    fn ranking_and_failures() {
        let mut pool = ProxyPool::with_entries(vec![
            entry("socks5h://1.1.1.1:1", 100, 0, 0),
            entry("socks5h://2.2.2.2:1", 900, 3, 0),
            entry("socks5h://3.3.3.3:1", 50, 0, 0),
        ]);
        // proven on the site first, then by latency
        assert_eq!(
            pool.best(3),
            vec![
                "socks5h://2.2.2.2:1",
                "socks5h://3.3.3.3:1",
                "socks5h://1.1.1.1:1"
            ]
        );
        pool.record_fail("socks5h://2.2.2.2:1");
        assert_eq!(
            pool.best(1),
            vec!["socks5h://3.3.3.3:1"],
            "a recent failure ranks below clean ones"
        );
        pool.record_fail("socks5h://2.2.2.2:1");
        assert_eq!(pool.healthy(), 2, "two failures in a row drop it");
        assert!(!pool.best(5).contains(&"socks5h://2.2.2.2:1".to_string()));
        pool.record_ok("socks5h://1.1.1.1:1");
        assert_eq!(pool.best(1), vec!["socks5h://1.1.1.1:1"]);
        assert_eq!(pool.summary(), "2 живих з 3");
    }

    #[test]
    fn validated_proxies_rank_higher() {
        let mut entries: Vec<PoolEntry> = (0..5)
            .map(|i| entry(&format!("socks5h://1.1.1.{i}:1"), 50 + i, 0, 0))
            .collect();
        entries[4].latency_ms = 900;
        entries[4].validated = true;
        let mut pool = ProxyPool::with_entries(entries);
        assert_eq!(
            pool.best(2)[0],
            "socks5h://1.1.1.4:1",
            "site check beats latency"
        );
        assert!(!pool.needs_refresh(Instant::now()), "fresh and healthy");
        pool.mark_stale();
        assert!(pool.needs_refresh(Instant::now()), "after a failed round");
    }

    #[test]
    fn merge_keeps_history() {
        let mut pool = ProxyPool::with_entries(vec![entry("socks5h://1.1.1.1:1", 100, 5, 2)]);
        pool.merge(vec![
            ("socks5h://1.1.1.1:1".into(), 300, false),
            ("socks5h://9.9.9.9:1".into(), 50, true),
        ]);
        let e = pool
            .entries
            .iter()
            .find(|e| e.url == "socks5h://1.1.1.1:1")
            .unwrap();
        assert_eq!((e.ok, e.fail_streak, e.latency_ms), (5, 1, 300));
        assert_eq!(
            pool.entries[0].url, "socks5h://1.1.1.1:1",
            "proven proxies are kept first"
        );
        assert_eq!(pool.entries[1].url, "socks5h://9.9.9.9:1");
    }

    #[test]
    fn refresh_scheduling() {
        let now = Instant::now();
        let mut pool = ProxyPool::default();
        assert!(pool.needs_refresh(now), "empty pool");
        pool.last_attempt = Some(now);
        assert!(
            !pool.needs_refresh(now),
            "not more often than MIN_REFRESH_GAP"
        );
        assert!(pool.needs_refresh(now + MIN_REFRESH_GAP));
        let full = ProxyPool::with_entries(
            (0..5)
                .map(|i| entry(&format!("http://1.1.1.{i}:80"), 10, 0, 0))
                .collect(),
        );
        assert!(!full.needs_refresh(now), "fresh and healthy");
    }
}
