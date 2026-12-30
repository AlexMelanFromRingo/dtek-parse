//! Data access for bots: reads the shared [`Store`], optionally running the producer
//! in-process (`direct` mode).
//!
//! Modes (env `DTEK_SOURCE`):
//! - `direct` — this process fetches DTEK itself and writes into its store
//!   (`SCHEDULE_DB_URL`, or the bot's own `DATABASE_URL` when unset). Another bot can use
//!   that same file as its source of truth in `db` mode.
//! - `db` — read-only consumer of `SCHEDULE_DB_URL`, written by `dtek-schedule-service`
//!   or by a bot running in `direct` mode. Address lookups are queued for the producer.
//!
//! When `DTEK_SOURCE` is unset, `SCHEDULE_DB_URL` alone implies `db` (backwards compatible).

use crate::address::{StreetCatalog, StreetHouses};
use crate::producer::{ProducerConfig, run_producer};
use crate::store::{ProducerStatus, Store, StoredSchedules};
use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};
use tracing::{info, warn};

/// Where schedule data comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMode {
    /// Fetch DTEK in-process and write to the store
    Direct,
    /// Only read the store written by someone else
    Db,
}

impl SourceMode {
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Direct => "direct (бот сам опитує ДТЕК)",
            Self::Db => "db (дані зі спільної БД)",
        }
    }
}

/// Data source configuration.
#[derive(Debug, Clone)]
pub struct DataConfig {
    pub mode: SourceMode,
    pub store_url: String,
    pub producer: ProducerConfig,
}

impl DataConfig {
    /// Build from env. `own_db_url` is the bot's local database (used as the store in
    /// `direct` mode when `SCHEDULE_DB_URL` is not set). `name` identifies the process.
    pub fn from_env(own_db_url: &str, name: &str) -> Result<Self> {
        let shared_url = std::env::var("SCHEDULE_DB_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mode = match std::env::var("DTEK_SOURCE")
            .ok()
            .map(|s| s.trim().to_lowercase())
        {
            Some(m) if matches!(m.as_str(), "direct" | "self" | "standalone" | "own") => {
                SourceMode::Direct
            }
            Some(m) if matches!(m.as_str(), "db" | "shared" | "worker" | "remote") => {
                SourceMode::Db
            }
            Some(m) if !m.is_empty() => bail!("Unknown DTEK_SOURCE '{}': use 'direct' or 'db'", m),
            _ if shared_url.is_some() => SourceMode::Db,
            _ => SourceMode::Direct,
        };
        let store_url = match (mode, shared_url) {
            (_, Some(url)) => url,
            (SourceMode::Direct, None) => own_db_url.to_string(),
            (SourceMode::Db, None) => bail!("DTEK_SOURCE=db requires SCHEDULE_DB_URL"),
        };
        Ok(Self {
            mode,
            store_url,
            producer: ProducerConfig::from_env(name),
        })
    }
}

/// Snapshot of what a bot can show in `/status`.
#[derive(Debug, Clone)]
pub struct ClientStatus {
    pub mode: SourceMode,
    pub version: i64,
    pub fact_update: String,
    pub checked_at: i64,
    pub groups: usize,
    pub catalog_size: usize,
    pub producer: ProducerStatus,
    /// Unix time until which the site is paused after failed loads
    pub site_retry_at: Option<i64>,
    /// Route to the site the producer uses ("проксі … · пул: 12 живих з 40")
    pub site_route: Option<String>,
}

struct ClientState {
    schedules: Arc<StoredSchedules>,
    catalog: Option<Arc<StreetCatalog>>,
    cek_text: Option<String>,
    /// `site_retry_at` published by the producer (0 = site available)
    site_retry_at: i64,
}

/// Shared data client used by both bots.
pub struct DataClient {
    store: Store,
    mode: SourceMode,
    wake: Arc<Notify>,
    state: RwLock<ClientState>,
    reload_lock: tokio::sync::Mutex<()>,
}

impl DataClient {
    /// Open the store, start the producer in `direct` mode and a background reloader.
    pub async fn start(cfg: DataConfig) -> Result<Arc<Self>> {
        info!(
            "Data source: {} — store {}",
            cfg.mode.describe(),
            cfg.store_url
        );
        let store = Store::open(&cfg.store_url).await?;
        let wake = Arc::new(Notify::new());
        let client = Arc::new(Self {
            store: store.clone(),
            mode: cfg.mode,
            wake: wake.clone(),
            state: RwLock::new(ClientState {
                schedules: Arc::new(StoredSchedules::default()),
                catalog: None,
                cek_text: None,
                site_retry_at: 0,
            }),
            reload_lock: tokio::sync::Mutex::new(()),
        });

        if cfg.mode == SourceMode::Direct {
            tokio::spawn(run_producer(store, cfg.producer, wake));
        }
        if let Err(e) = client.reload().await {
            warn!("Initial store read failed: {}", e);
        }

        let bg = client.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                if let Err(e) = bg.reload().await {
                    warn!("Store reload failed: {}", e);
                }
            }
        });
        Ok(client)
    }

    pub fn mode(&self) -> SourceMode {
        self.mode
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Re-read the store if anything changed. Returns true when schedules changed.
    pub async fn reload(&self) -> Result<bool> {
        // Serialize reloads so an older read can never overwrite a newer one.
        let _guard = self.reload_lock.lock().await;
        let version = self.store.schedules_version().await?;
        let checked_at: i64 = self
            .store
            .meta("schedules_checked_at")
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let catalog_version = self.store.streets_version().await?;
        let (cur_version, cur_checked, cur_catalog) = {
            let st = self.state.read().await;
            (
                st.schedules.version,
                st.schedules.checked_at,
                st.catalog.as_ref().map(|c| c.version.clone()),
            )
        };

        let mut changed = false;
        let mut new_schedules = None;
        if version != cur_version || checked_at != cur_checked || cur_version == 0 {
            // One consistent snapshot: rows and version always match.
            let s = self.store.load_schedules().await?;
            if s.version >= cur_version {
                changed = s.version != cur_version;
                new_schedules = Some(Arc::new(s));
            }
        }
        let new_catalog = if catalog_version.is_some() && catalog_version != cur_catalog {
            self.store.load_catalog().await?.map(Arc::new)
        } else {
            None
        };
        let cek_text = self.store.meta("cek_text").await?;
        let site_retry_at = self
            .store
            .meta("site_retry_at")
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let mut st = self.state.write().await;
        if let Some(s) = new_schedules {
            st.schedules = s;
        }
        if let Some(c) = new_catalog {
            info!("Street catalog loaded: {} settlements", c.cities.len());
            st.catalog = Some(c);
        }
        st.cek_text = cek_text;
        st.site_retry_at = site_retry_at;
        Ok(changed)
    }

    /// Current schedules (may be empty right after the first start).
    pub async fn schedules(&self) -> Arc<StoredSchedules> {
        self.state.read().await.schedules.clone()
    }

    /// Wait until schedules are available (first start in `direct` mode).
    pub async fn wait_for_schedules(&self, timeout: Duration) -> Arc<StoredSchedules> {
        let deadline = Instant::now() + timeout;
        loop {
            let s = self.schedules().await;
            if !s.schedules.is_empty() || Instant::now() >= deadline {
                return s;
            }
            self.wake.notify_one();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = self.reload().await;
        }
    }

    pub async fn catalog(&self) -> Option<Arc<StreetCatalog>> {
        self.state.read().await.catalog.clone()
    }

    pub async fn cek_text(&self) -> Option<String> {
        self.state.read().await.cek_text.clone()
    }

    /// Unix time of the producer's next attempt while the DTEK site is paused
    /// after failed loads; `None` when the site is available.
    pub async fn site_retry_at(&self) -> Option<i64> {
        let at = self.state.read().await.site_retry_at;
        (at > Utc::now().timestamp()).then_some(at)
    }

    /// Warning to show next to schedules when they have not been refreshed for long.
    pub async fn schedule_staleness<M: crate::render::Markup>(&self, m: &M) -> Option<String> {
        let checked_at = self.state.read().await.schedules.checked_at;
        crate::render::staleness_note(
            m,
            checked_at,
            Utc::now().timestamp(),
            self.site_retry_at().await,
        )
    }

    /// Cached street data only (no network).
    pub async fn cached_street(&self, city: &str, street: &str) -> Result<Option<StreetHouses>> {
        self.store.load_street_houses(city, street).await
    }

    /// Street houses not older than `max_age`; asks the producer and waits up to `wait`.
    /// Falls back to stale data when the producer does not answer in time.
    pub async fn street_houses(
        &self,
        city: &str,
        street: &str,
        max_age: Duration,
        wait: Duration,
    ) -> Result<StreetHouses> {
        let cached = self.store.load_street_houses(city, street).await?;
        let now = Utc::now().timestamp();
        if let Some(sh) = &cached
            && now - sh.fetched_at <= max_age.as_secs() as i64
        {
            return Ok(sh.clone());
        }

        let requested_at = now;
        self.store.request_street(city, street).await?;
        self.wake.notify_one();

        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(sh) = self.store.load_street_houses(city, street).await?
                && sh.fetched_at >= requested_at
            {
                return Ok(sh);
            }
            if let Some(err) = self
                .store
                .street_error_since(city, street, requested_at)
                .await?
            {
                return cached.ok_or_else(|| anyhow!(err));
            }
        }
        cached.ok_or_else(|| match self.mode {
            SourceMode::Db => {
                anyhow!("Сервіс даних не відповів вчасно (чи запущено dtek-schedule-service?)")
            }
            SourceMode::Direct => anyhow!("ДТЕК не відповів вчасно, спробуйте пізніше"),
        })
    }

    /// Non-blocking: queue a street fetch if the cache is missing or older than `max_age`.
    pub async fn prefetch_street(
        &self,
        city: &str,
        street: &str,
        max_age: Duration,
    ) -> Result<Option<StreetHouses>> {
        let cached = self.store.load_street_houses(city, street).await?;
        let stale = cached
            .as_ref()
            .is_none_or(|sh| Utc::now().timestamp() - sh.fetched_at > max_age.as_secs() as i64);
        if stale {
            self.store.request_street(city, street).await?;
            self.wake.notify_one();
        }
        Ok(cached)
    }

    /// Publish the streets this bot needs refreshed regularly.
    pub async fn watch_streets(&self, consumer: &str, streets: &[(String, String)]) -> Result<()> {
        self.store.set_watched_streets(consumer, streets).await
    }

    /// Ask for a full refresh (rate limited by the producer).
    pub async fn request_refresh(&self) -> Result<()> {
        self.store.request_full_refresh().await?;
        self.wake.notify_one();
        Ok(())
    }

    pub async fn status(&self) -> ClientStatus {
        let st = self.state.read().await;
        ClientStatus {
            mode: self.mode,
            version: st.schedules.version,
            fact_update: st.schedules.fact_update.clone(),
            checked_at: st.schedules.checked_at,
            groups: st.schedules.schedules.len(),
            catalog_size: st.catalog.as_ref().map(|c| c.cities.len()).unwrap_or(0),
            producer: self.store.producer_status().await.unwrap_or_default(),
            site_retry_at: (st.site_retry_at > Utc::now().timestamp()).then_some(st.site_retry_at),
            site_route: self.store.meta("site_route").await.ok().flatten(),
        }
    }
}
