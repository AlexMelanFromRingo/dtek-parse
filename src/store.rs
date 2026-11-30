//! Shared schedule store (SQLite).
//!
//! One process (the *producer*: `dtek-schedule-service` or a bot in `direct` mode)
//! writes DTEK data here; any number of bots read it. Bots ask for address data by
//! queueing street requests and by publishing the list of streets they watch —
//! the producer serves both. The database file is the only coordination point,
//! so the bots never contact DTEK themselves in `db` mode.

use crate::address::{StreetCatalog, StreetHouses};
use crate::model::ScheduleData;
use crate::site::{ScheduleSnapshot, content_hash};
use anyhow::{Context, Result};
use chrono::Utc;
use sqlx::Row;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::time::Duration;

/// Open a SQLite pool with settings suitable for several processes sharing one file.
pub async fn connect_sqlite(url: &str, max_connections: u32) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(url)
        .with_context(|| format!("Invalid SQLite URL: {}", url))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(15));
    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(options)
        .await
        .with_context(|| format!("Failed to open database {}", url))
}

fn now() -> i64 {
    Utc::now().timestamp()
}

/// Schedules as stored, plus metadata.
#[derive(Debug, Clone, Default)]
pub struct StoredSchedules {
    /// Incremented whenever schedule content changes
    pub version: i64,
    /// DTEK update string
    pub fact_update: String,
    /// Unix seconds of the last successful check against DTEK
    pub checked_at: i64,
    pub schedules: HashMap<String, ScheduleData>,
    pub group_names: BTreeMap<String, String>,
}

/// Producer health information.
#[derive(Debug, Clone, Default)]
pub struct ProducerStatus {
    pub holder: Option<String>,
    pub heartbeat_at: Option<i64>,
    pub last_error: Option<(String, i64)>,
}

/// Shared store handle.
#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Open (and migrate) the store.
    pub async fn open(url: &str) -> Result<Self> {
        let pool = connect_sqlite(url, 4).await?;
        let store = Self { pool };
        store.init_schema().await?;
        Ok(store)
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    async fn init_schema(&self) -> Result<()> {
        let statements = [
            "CREATE TABLE IF NOT EXISTS schedules (
                group_name TEXT PRIMARY KEY,
                data TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS store_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS street_houses (
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                data TEXT NOT NULL,
                fetched_at INTEGER NOT NULL,
                PRIMARY KEY (city, street)
            )",
            "CREATE TABLE IF NOT EXISTS street_errors (
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                error TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (city, street)
            )",
            "CREATE TABLE IF NOT EXISTS street_requests (
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                requested_at INTEGER NOT NULL,
                PRIMARY KEY (city, street)
            )",
            "CREATE TABLE IF NOT EXISTS street_watch (
                consumer TEXT NOT NULL,
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (consumer, city, street)
            )",
        ];
        for sql in statements {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    // ── meta ────────────────────────────────────────────────────────────────

    pub async fn meta_with_time(&self, key: &str) -> Result<Option<(String, i64)>> {
        let row = sqlx::query("SELECT value, updated_at FROM store_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| (r.get("value"), r.get("updated_at"))))
    }

    pub async fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.meta_with_time(key).await?.map(|(v, _)| v))
    }

    pub async fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO store_meta (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── schedules ───────────────────────────────────────────────────────────

    fn snapshot_hash(snap: &ScheduleSnapshot) -> String {
        let mut groups: Vec<&String> = snap.schedules.keys().collect();
        groups.sort();
        let mut canon = snap.fact_update.clone();
        for g in groups {
            let data = &snap.schedules[g];
            canon.push('|');
            canon.push_str(g);
            for date in data.get_sorted_dates() {
                canon.push(':');
                canon.push_str(date);
                for h in &data.schedules[date].hours {
                    canon.push_str(h.status.emoji());
                }
            }
        }
        content_hash(&canon)
    }

    /// Store a snapshot. Returns `true` when the content changed (version bumped).
    pub async fn save_schedules(&self, snap: &ScheduleSnapshot) -> Result<bool> {
        let ts = now();
        let hash = Self::snapshot_hash(snap);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let old_hash: Option<String> =
            sqlx::query("SELECT value FROM store_meta WHERE key = 'schedules_hash'")
                .fetch_optional(&mut *tx)
                .await?
                .map(|r| r.get("value"));
        let upsert_meta = "INSERT INTO store_meta (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at";

        let changed = old_hash.as_deref() != Some(hash.as_str());
        if changed {
            sqlx::query("DELETE FROM schedules")
                .execute(&mut *tx)
                .await?;
            for (group, data) in &snap.schedules {
                sqlx::query(
                    "INSERT INTO schedules (group_name, data, updated_at) VALUES (?, ?, ?)",
                )
                .bind(group)
                .bind(serde_json::to_string(data)?)
                .bind(ts)
                .execute(&mut *tx)
                .await?;
            }
            let version: i64 =
                sqlx::query("SELECT value FROM store_meta WHERE key = 'schedules_version'")
                    .fetch_optional(&mut *tx)
                    .await?
                    .and_then(|r| r.get::<String, _>("value").parse().ok())
                    .unwrap_or(0);
            for (k, v) in [
                ("schedules_hash", hash),
                ("schedules_version", (version + 1).to_string()),
                ("fact_update", snap.fact_update.clone()),
            ] {
                sqlx::query(upsert_meta)
                    .bind(k)
                    .bind(v)
                    .bind(ts)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if !snap.group_names.is_empty() {
            sqlx::query(upsert_meta)
                .bind("group_names")
                .bind(serde_json::to_string(&snap.group_names)?)
                .bind(ts)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(upsert_meta)
            .bind("schedules_checked_at")
            .bind(ts.to_string())
            .bind(ts)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Mark that DTEK was checked and nothing changed.
    pub async fn touch_schedules_checked(&self) -> Result<()> {
        self.set_meta("schedules_checked_at", &now().to_string())
            .await
    }

    pub async fn schedules_version(&self) -> Result<i64> {
        Ok(self
            .meta("schedules_version")
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Read schedules and their metadata from one consistent snapshot.
    pub async fn load_schedules(&self) -> Result<StoredSchedules> {
        // A deferred read transaction pins one WAL snapshot for all reads below.
        let mut tx = self.pool.begin().await?;
        let mut meta: HashMap<String, String> = HashMap::new();
        for row in sqlx::query(
            "SELECT key, value FROM store_meta
             WHERE key IN ('schedules_version', 'fact_update', 'schedules_checked_at', 'group_names')",
        )
        .fetch_all(&mut *tx)
        .await?
        {
            meta.insert(row.get("key"), row.get("value"));
        }
        let rows = sqlx::query("SELECT group_name, data FROM schedules")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;

        let mut schedules = HashMap::new();
        for row in rows {
            let group: String = row.get("group_name");
            let data: String = row.get("data");
            match serde_json::from_str::<ScheduleData>(&data) {
                Ok(sd) => {
                    schedules.insert(group, sd);
                }
                Err(e) => tracing::warn!("Corrupt schedule row for {}: {}", group, e),
            }
        }
        Ok(StoredSchedules {
            version: meta
                .get("schedules_version")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            fact_update: meta.get("fact_update").cloned().unwrap_or_default(),
            checked_at: meta
                .get("schedules_checked_at")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            schedules,
            group_names: meta
                .get("group_names")
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default(),
        })
    }

    // ── street catalog ──────────────────────────────────────────────────────

    /// Store the raw `DisconSchedule.streets` JSON (no-op when unchanged).
    pub async fn save_streets(&self, json: &str) -> Result<bool> {
        let version = content_hash(json);
        if self.meta("streets_version").await?.as_deref() == Some(version.as_str()) {
            return Ok(false);
        }
        self.set_meta("streets", json).await?;
        self.set_meta("streets_version", &version).await?;
        Ok(true)
    }

    pub async fn streets_version(&self) -> Result<Option<String>> {
        self.meta("streets_version").await
    }

    pub async fn load_catalog(&self) -> Result<Option<StreetCatalog>> {
        let Some(json) = self.meta("streets").await? else {
            return Ok(None);
        };
        let version = self
            .streets_version()
            .await?
            .unwrap_or_else(|| content_hash(&json));
        let map: BTreeMap<String, Vec<String>> =
            serde_json::from_str(&json).context("Corrupt streets catalog")?;
        Ok(Some(StreetCatalog::new(&map, version)))
    }

    // ── houses ──────────────────────────────────────────────────────────────

    pub async fn save_street_houses(&self, sh: &StreetHouses) -> Result<()> {
        sqlx::query(
            "INSERT INTO street_houses (city, street, data, fetched_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(city, street) DO UPDATE SET data = excluded.data, fetched_at = excluded.fetched_at",
        )
        .bind(&sh.city)
        .bind(&sh.street)
        .bind(serde_json::to_string(sh)?)
        .bind(sh.fetched_at)
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM street_errors WHERE city = ? AND street = ?")
            .bind(&sh.city)
            .bind(&sh.street)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_street_error(&self, city: &str, street: &str, error: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO street_errors (city, street, error, at) VALUES (?, ?, ?, ?)
             ON CONFLICT(city, street) DO UPDATE SET error = excluded.error, at = excluded.at",
        )
        .bind(city)
        .bind(street)
        .bind(error)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Error recorded for a street at or after `since`.
    pub async fn street_error_since(
        &self,
        city: &str,
        street: &str,
        since: i64,
    ) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT error FROM street_errors WHERE city = ? AND street = ? AND at >= ?",
        )
        .bind(city)
        .bind(street)
        .bind(since)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get("error")))
    }

    pub async fn load_street_houses(
        &self,
        city: &str,
        street: &str,
    ) -> Result<Option<StreetHouses>> {
        let row = sqlx::query("SELECT data FROM street_houses WHERE city = ? AND street = ?")
            .bind(city)
            .bind(street)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(r) => serde_json::from_str(&r.get::<String, _>("data")).ok(),
            None => None,
        })
    }

    /// `fetched_at` of every cached street (cheap change polling for notifiers).
    pub async fn street_fetch_times(&self) -> Result<HashMap<(String, String), i64>> {
        let rows = sqlx::query("SELECT city, street, fetched_at FROM street_houses")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| ((r.get("city"), r.get("street")), r.get("fetched_at")))
            .collect())
    }

    // ── requests & watch list ───────────────────────────────────────────────

    /// Ask the producer to (re)fetch a street soon.
    pub async fn request_street(&self, city: &str, street: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO street_requests (city, street, requested_at) VALUES (?, ?, ?)
             ON CONFLICT(city, street) DO UPDATE SET requested_at = excluded.requested_at",
        )
        .bind(city)
        .bind(street)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Pop up to `limit` pending street requests (oldest first).
    pub async fn take_street_requests(&self, limit: i64) -> Result<Vec<(String, String)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows =
            sqlx::query("SELECT city, street FROM street_requests ORDER BY requested_at LIMIT ?")
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
        let items: Vec<(String, String)> = rows
            .into_iter()
            .map(|r| (r.get("city"), r.get("street")))
            .collect();
        for (city, street) in &items {
            sqlx::query("DELETE FROM street_requests WHERE city = ? AND street = ?")
                .bind(city)
                .bind(street)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(items)
    }

    pub async fn has_street_requests(&self) -> Result<bool> {
        Ok(sqlx::query("SELECT 1 FROM street_requests LIMIT 1")
            .fetch_optional(&self.pool)
            .await?
            .is_some())
    }

    /// Replace the set of streets watched by `consumer` (e.g. "telegram").
    pub async fn set_watched_streets(
        &self,
        consumer: &str,
        streets: &[(String, String)],
    ) -> Result<()> {
        let ts = now();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM street_watch WHERE consumer = ?")
            .bind(consumer)
            .execute(&mut *tx)
            .await?;
        for (city, street) in streets {
            sqlx::query("INSERT OR REPLACE INTO street_watch (consumer, city, street, updated_at) VALUES (?, ?, ?, ?)")
                .bind(consumer)
                .bind(city)
                .bind(street)
                .bind(ts)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Streets watched by any consumer that refreshed its list within `max_age`.
    pub async fn watched_streets(&self, max_age: Duration) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query("SELECT DISTINCT city, street FROM street_watch WHERE updated_at >= ? ORDER BY city, street")
            .bind(now() - max_age.as_secs() as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("city"), r.get("street")))
            .collect())
    }

    /// Ask the producer for a full page refresh.
    pub async fn request_full_refresh(&self) -> Result<()> {
        self.set_meta("refresh_requested", &now().to_string()).await
    }

    /// Non-blocking WAL checkpoint (keeps the main `.db` file current for backups).
    pub async fn checkpoint(&self) -> Result<()> {
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ── producer lease ──────────────────────────────────────────────────────

    /// Take or renew the producer lease. Only one producer per store does network work.
    pub async fn try_acquire_lease(&self, holder: &str, ttl: Duration) -> Result<bool> {
        let ts = now();
        let result = sqlx::query(
            "INSERT INTO store_meta (key, value, updated_at) VALUES ('producer_lease', ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
             WHERE store_meta.value = excluded.value OR store_meta.updated_at < ?",
        )
        .bind(holder)
        .bind(ts)
        .bind(ts - ttl.as_secs() as i64)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn record_error(&self, error: &str) -> Result<()> {
        self.set_meta("last_error", error).await
    }

    pub async fn producer_status(&self) -> Result<ProducerStatus> {
        let lease = self.meta_with_time("producer_lease").await?;
        Ok(ProducerStatus {
            holder: lease.as_ref().map(|(v, _)| v.clone()),
            heartbeat_at: lease.map(|(_, t)| t),
            last_error: self.meta_with_time("last_error").await?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DaySchedule;

    async fn mem_store() -> Store {
        // Each in-memory connection is its own database; use one connection.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let store = Store { pool };
        store.init_schema().await.unwrap();
        store
    }

    fn snapshot(status: &str) -> ScheduleSnapshot {
        let hours = serde_json::json!({"1": status, "2": "yes"});
        let day = DaySchedule::from_fact(1795989600, &hours);
        let data = ScheduleData {
            address: None,
            group: "GPV1.1".into(),
            group_name: "Черга 1.1".into(),
            update_time: "u".into(),
            fetched_at: Utc::now(),
            schedules: HashMap::from([(day.date.clone(), day)]),
        };
        ScheduleSnapshot {
            fact_update: "u".into(),
            schedules: HashMap::from([("GPV1.1".to_string(), data)]),
            group_names: BTreeMap::from([("GPV1.1".to_string(), "Черга 1.1".to_string())]),
        }
    }

    #[tokio::test]
    async fn schedules_roundtrip_and_versioning() {
        let store = mem_store().await;
        assert!(store.save_schedules(&snapshot("no")).await.unwrap());
        assert!(!store.save_schedules(&snapshot("no")).await.unwrap());
        assert!(store.save_schedules(&snapshot("yes")).await.unwrap());
        let loaded = store.load_schedules().await.unwrap();
        assert_eq!(loaded.version, 2);
        assert_eq!(loaded.schedules.len(), 1);
        assert_eq!(loaded.group_names["GPV1.1"], "Черга 1.1");
        assert_eq!(loaded.fact_update, "u");
    }

    #[tokio::test]
    async fn requests_watch_and_lease() {
        let store = mem_store().await;
        store.request_street("м. Дніпро", "вул. А").await.unwrap();
        store.request_street("м. Дніпро", "вул. А").await.unwrap();
        assert!(store.has_street_requests().await.unwrap());
        assert_eq!(store.take_street_requests(10).await.unwrap().len(), 1);
        assert!(!store.has_street_requests().await.unwrap());

        store
            .set_watched_streets("tg", &[("м. Дніпро".into(), "вул. А".into())])
            .await
            .unwrap();
        store
            .set_watched_streets(
                "ds",
                &[
                    ("м. Дніпро".into(), "вул. А".into()),
                    ("м. Дніпро".into(), "вул. Б".into()),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .watched_streets(Duration::from_secs(60))
                .await
                .unwrap()
                .len(),
            2
        );

        assert!(
            store
                .try_acquire_lease("a", Duration::from_secs(60))
                .await
                .unwrap()
        );
        assert!(
            store
                .try_acquire_lease("a", Duration::from_secs(60))
                .await
                .unwrap()
        );
        assert!(
            !store
                .try_acquire_lease("b", Duration::from_secs(60))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn street_houses_roundtrip() {
        let store = mem_store().await;
        let answer = serde_json::json!({"result": true, "data": {"1": {"sub_type_reason": ["GPV2.1"]}}, "updateTimestamp": "t"});
        let sh = StreetHouses::from_answer("м. X", "вул. Y", &answer, 42);
        store.save_street_houses(&sh).await.unwrap();
        let loaded = store
            .load_street_houses("м. X", "вул. Y")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.houses["1"].groups, vec!["GPV2.1"]);
        assert_eq!(
            store.street_fetch_times().await.unwrap()[&("м. X".to_string(), "вул. Y".to_string())],
            42
        );
        store
            .save_street_error("м. X", "вул. Z", "boom")
            .await
            .unwrap();
        assert_eq!(
            store
                .street_error_since("м. X", "вул. Z", 0)
                .await
                .unwrap()
                .as_deref(),
            Some("boom")
        );
    }
}
