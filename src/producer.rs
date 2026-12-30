//! The producer: the only component that talks to the DTEK website.
//!
//! It runs inside `dtek-schedule-service`, or inside a bot in `direct` mode, and keeps
//! the shared [`Store`] up to date:
//! - full page load every `full_refresh` (schedules + street catalog + session),
//! - cheap `checkDisconUpdate` polls in between (only downloads data when DTEK changed it),
//! - on-demand street lookups queued by bots,
//! - periodic refresh of streets that have address subscriptions.

use crate::site::DtekSession;
use crate::store::Store;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

/// Producer timings.
#[derive(Debug, Clone)]
pub struct ProducerConfig {
    /// Full page reload interval
    pub full_refresh: Duration,
    /// `checkDisconUpdate` interval
    pub update_check: Duration,
    /// Refresh interval for watched streets (address subscriptions)
    pub street_refresh: Duration,
    /// How often the request queue is polled (bots in other processes)
    pub poll_interval: Duration,
    /// Lease holder name (diagnostics)
    pub holder: String,
}

fn env_minutes(name: &str, default: u64) -> Duration {
    let minutes = std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default);
    Duration::from_secs(minutes * 60)
}

impl ProducerConfig {
    /// Read timings from the environment:
    /// `SCHEDULE_REFRESH_MINUTES` (fallback `CACHE_DURATION_MINUTES`, default 30),
    /// `UPDATE_CHECK_MINUTES` (default 5), `ADDRESS_REFRESH_MINUTES` (default 10).
    pub fn from_env(holder: &str) -> Self {
        let full_default = std::env::var("CACHE_DURATION_MINUTES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(30);
        Self {
            full_refresh: env_minutes("SCHEDULE_REFRESH_MINUTES", full_default),
            update_check: env_minutes("UPDATE_CHECK_MINUTES", 5),
            street_refresh: env_minutes("ADDRESS_REFRESH_MINUTES", 10),
            poll_interval: Duration::from_secs(2),
            // Stable name (no PID): a restarted process takes its own lease back immediately.
            holder: holder.to_string(),
        }
    }
}

const LEASE_TTL: Duration = Duration::from_secs(180);
/// How often the lease is renewed (fewer writes to the shared file)
const LEASE_RENEW: Duration = Duration::from_secs(30);
/// Watch lists not refreshed for this long are ignored (consumer gone)
const WATCH_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Pause between consecutive AJAX calls
const AJAX_SPACING: Duration = Duration::from_millis(800);
/// Back-off after a failed full refresh
const FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// On-demand requests younger than this reuse the cached street
const REQUEST_REUSE_SECS: i64 = 60;
/// Minimal interval between forced refreshes requested by users
const FORCED_REFRESH_MIN_GAP: Duration = Duration::from_secs(90);
/// Daily refresh of the ЦЕК text
const CEK_TEXT_REFRESH: Duration = Duration::from_secs(24 * 3600);

type SharedSession = Arc<Mutex<DtekSession>>;

async fn with_session<T, F>(session: &SharedSession, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut DtekSession) -> Result<T> + Send + 'static,
{
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        let mut guard = session.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    })
    .await?
}

struct Producer {
    store: Store,
    cfg: ProducerConfig,
    session: SharedSession,
    /// When the last full refresh was attempted
    last_full: Option<Instant>,
    /// Next scheduled full refresh (None = now)
    next_full: Option<Instant>,
    /// Next scheduled update check (None = now)
    next_check: Option<Instant>,
    last_cek: Option<Instant>,
    blocked_until: Option<Instant>,
    street_attempts: HashMap<(String, String), Instant>,
    lease_renewed: Option<Instant>,
    lease_warned: bool,
    /// Last value written to `site_retry_at` (avoids a write every tick)
    published_retry_at: Option<i64>,
    /// Last value written to `site_route`
    published_route: Option<String>,
}

impl Producer {
    fn due(last: Option<Instant>, every: Duration) -> bool {
        last.is_none_or(|t| t.elapsed() >= every)
    }

    fn reached(at: Option<Instant>) -> bool {
        at.is_none_or(|t| Instant::now() >= t)
    }

    fn network_paused(&self) -> bool {
        self.blocked_until.is_some_and(|t| Instant::now() < t)
    }

    async fn fetch_street(&mut self, city: &str, street: &str) {
        self.street_attempts
            .insert((city.to_string(), street.to_string()), Instant::now());
        let (c, s) = (city.to_string(), street.to_string());
        match with_session(&self.session, move |sess| sess.get_home_num(&c, &s)).await {
            Ok(houses) => {
                debug!(
                    "Street fetched: {}, {} ({} houses)",
                    city,
                    street,
                    houses.houses.len()
                );
                if let Err(e) = self.store.save_street_houses(&houses).await {
                    error!("Failed to store street {}, {}: {}", city, street, e);
                }
            }
            Err(e) => {
                warn!("Street fetch failed for {}, {}: {}", city, street, e);
                let _ = self
                    .store
                    .save_street_error(city, street, &e.to_string())
                    .await;
            }
        }
        tokio::time::sleep(AJAX_SPACING).await;
    }

    async fn full_refresh(&mut self) {
        info!("Producer: full DTEK page refresh");
        let now = Instant::now();
        self.last_full = Some(now);
        self.next_full = Some(now + self.cfg.full_refresh);
        self.next_check = Some(now + self.cfg.update_check);
        match with_session(&self.session, |s| s.load_page()).await {
            Ok(page) => {
                match self.store.save_schedules(&page.snapshot).await {
                    Ok(true) => info!(
                        "Schedules updated: {} groups, DTEK update {}",
                        page.snapshot.schedules.len(),
                        page.snapshot.fact_update
                    ),
                    Ok(false) => debug!("Schedules unchanged"),
                    Err(e) => error!("Failed to store schedules: {}", e),
                }
                match self.store.save_streets(&page.streets_json).await {
                    Ok(true) => info!(
                        "Street catalog updated ({} settlements)",
                        page.streets.len()
                    ),
                    Ok(false) => {}
                    Err(e) => error!("Failed to store street catalog: {}", e),
                }
                let _ = self
                    .store
                    .set_meta("show_cur_outage", &page.show_cur_outage.to_string())
                    .await;
                let _ = self.store.checkpoint().await;
                if Self::due(self.last_cek, CEK_TEXT_REFRESH) {
                    self.last_cek = Some(Instant::now());
                    match with_session(&self.session, |s| s.get_cek_text()).await {
                        Ok(text) if !text.is_empty() => {
                            let _ = self.store.set_meta("cek_text", &text).await;
                        }
                        Ok(_) => {}
                        Err(e) => warn!("getCekText failed: {}", e),
                    }
                }
            }
            Err(e) => {
                error!("Full refresh failed: {}", e);
                let _ = self
                    .store
                    .record_error(&format!("full refresh: {}", e))
                    .await;
                // retry after the back-off instead of the normal interval
                self.next_full = Some(Instant::now() + FAILURE_BACKOFF.min(self.cfg.full_refresh));
                self.blocked_until = Some(Instant::now() + Duration::from_secs(60));
            }
        }
    }

    async fn update_check(&mut self) {
        self.next_check = Some(Instant::now() + self.cfg.update_check);
        let last_update = self
            .store
            .meta("fact_update")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if last_update.is_empty() {
            self.full_refresh().await;
            return;
        }
        debug!("Producer: checkDisconUpdate ({})", last_update);
        match with_session(&self.session, move |s| s.check_update(&last_update)).await {
            Ok(Some(snapshot)) => match self.store.save_schedules(&snapshot).await {
                Ok(true) => info!(
                    "Schedules updated via checkDisconUpdate (DTEK update {})",
                    snapshot.fact_update
                ),
                Ok(false) => {}
                Err(e) => error!("Failed to store schedules: {}", e),
            },
            Ok(None) => {
                let _ = self.store.touch_schedules_checked().await;
            }
            Err(e) => {
                warn!("checkDisconUpdate failed: {}", e);
                let _ = self
                    .store
                    .record_error(&format!("update check: {}", e))
                    .await;
            }
        }
    }

    async fn forced_refresh_requested(&self) -> bool {
        let Ok(Some((_, requested_at))) = self.store.meta_with_time("refresh_requested").await
        else {
            return false;
        };
        let since_full = self.last_full.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
        let requested_ago = (chrono::Utc::now().timestamp() - requested_at).max(0) as u64;
        // requested after our last full refresh, and not too often
        Duration::from_secs(requested_ago) < since_full && since_full >= FORCED_REFRESH_MIN_GAP
    }

    async fn serve_requests(&mut self) {
        let requests = match self.store.take_street_requests(5).await {
            Ok(r) => r,
            Err(e) => {
                error!("Failed to read street requests: {}", e);
                return;
            }
        };
        let now = chrono::Utc::now().timestamp();
        for (city, street) in requests {
            let fresh = matches!(
                self.store.load_street_houses(&city, &street).await,
                Ok(Some(ref sh)) if now - sh.fetched_at < REQUEST_REUSE_SECS
            );
            if fresh {
                // Touch so the waiting bot sees a "new enough" answer
                if let Ok(Some(mut sh)) = self.store.load_street_houses(&city, &street).await {
                    sh.fetched_at = now;
                    let _ = self.store.save_street_houses(&sh).await;
                }
                continue;
            }
            self.fetch_street(&city, &street).await;
        }
    }

    async fn refresh_watched(&mut self) {
        let watched = match self.store.watched_streets(WATCH_MAX_AGE).await {
            Ok(w) => w,
            Err(e) => {
                error!("Failed to read watch list: {}", e);
                return;
            }
        };
        if watched.is_empty() {
            return;
        }
        let fetch_times = self.store.street_fetch_times().await.unwrap_or_default();
        let now = chrono::Utc::now().timestamp();
        let refresh_secs = self.cfg.street_refresh.as_secs() as i64;
        let retry_gap = self.cfg.street_refresh / 2;
        let due: Vec<(String, String)> = watched
            .into_iter()
            .filter(|key| fetch_times.get(key).is_none_or(|t| now - t >= refresh_secs))
            .filter(|key| {
                self.street_attempts
                    .get(key)
                    .is_none_or(|t| t.elapsed() >= retry_gap)
            })
            .take(2) // a few per tick, so user requests are not delayed
            .collect();
        for (city, street) in due {
            self.fetch_street(&city, &street).await;
        }
    }

    async fn tick(&mut self) {
        let renew = Self::due(self.lease_renewed, LEASE_RENEW);
        let lease = if renew {
            self.store
                .try_acquire_lease(&self.cfg.holder, LEASE_TTL)
                .await
        } else {
            Ok(true)
        };
        match lease {
            Ok(true) => {
                if renew {
                    self.lease_renewed = Some(Instant::now());
                }
                self.lease_warned = false;
            }
            Ok(false) => {
                self.lease_renewed = None;
                if !self.lease_warned {
                    warn!("Another producer holds the lease for this store; standing by");
                    self.lease_warned = true;
                }
                return;
            }
            Err(e) => {
                error!("Lease check failed: {}", e);
                return;
            }
        }
        if !self.network_paused() {
            // Interactive requests first
            self.serve_requests().await;

            if Self::reached(self.next_full) || self.forced_refresh_requested().await {
                self.full_refresh().await;
            } else if Self::reached(self.next_check) {
                self.update_check().await;
            }

            self.refresh_watched().await;
        }
        self.publish_site_state().await;
    }

    /// Publish until when the site is paused (`site_retry_at`, 0 = available),
    /// so bots can tell users that data is stale instead of waiting for it.
    async fn publish_site_state(&mut self) {
        let (until, route) = {
            let session = self.session.lock().unwrap_or_else(|p| p.into_inner());
            (
                session.unavailable_until().unwrap_or(0),
                session.route_summary(),
            )
        };
        if self.published_route.as_deref() != Some(route.as_str()) {
            match self.store.set_meta("site_route", &route).await {
                Ok(()) => {
                    info!("Route to the DTEK site: {}", route);
                    self.published_route = Some(route);
                }
                Err(e) => warn!("Failed to publish route: {}", e),
            }
        }
        // Ignore sub-minute jitter of the computed deadline
        if self
            .published_retry_at
            .is_some_and(|p| (p - until).abs() < 60)
        {
            return;
        }
        match self
            .store
            .set_meta("site_retry_at", &until.to_string())
            .await
        {
            Ok(()) => self.published_retry_at = Some(until),
            Err(e) => warn!("Failed to publish site state: {}", e),
        }
    }
}

/// Run the producer forever. `wake` lets in-process bots skip the poll delay.
pub async fn run_producer(store: Store, cfg: ProducerConfig, wake: Arc<Notify>) {
    info!(
        "Producer started (full refresh {}m, update check {}m, address refresh {}m) via {}, routes: {}",
        cfg.full_refresh.as_secs() / 60,
        cfg.update_check.as_secs() / 60,
        cfg.street_refresh.as_secs() / 60,
        crate::site::detect_curl().description,
        crate::site::Route::from_env()
            .iter()
            .map(|r| r.display())
            .collect::<Vec<_>>()
            .join(" → ")
    );
    let poll = cfg.poll_interval;
    let mut producer = Producer {
        store,
        cfg,
        session: Arc::new(Mutex::new(DtekSession::new())),
        last_full: None,
        next_full: None,
        next_check: None,
        last_cek: None,
        blocked_until: None,
        street_attempts: HashMap::new(),
        lease_renewed: None,
        lease_warned: false,
        published_retry_at: None,
        published_route: None,
    };
    loop {
        producer.tick().await;
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(poll) => {}
        }
    }
}
