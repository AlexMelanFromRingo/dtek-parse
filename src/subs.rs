//! Bot-local subscriptions and change-detection snapshots.
//!
//! Each bot keeps its own subscriptions database (`DATABASE_URL`); the schedule store
//! may be shared. IDs are `i64` (Telegram ids and Discord snowflakes both fit).

use crate::address::{AddressKey, HouseInfo};
use crate::model::ScheduleData;
use anyhow::Result;
use chrono::Utc;
use sqlx::Row;
use sqlx::sqlite::SqlitePool;
use std::collections::HashMap;

/// Max address subscriptions per user.
pub const MAX_ADDRESSES_PER_USER: i64 = 10;

/// Address subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressSub {
    pub id: i64,
    pub user_id: i64,
    pub chat_id: i64,
    pub key: AddressKey,
}

/// Result of an address subscription attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddAddress {
    Added(i64),
    AlreadyExists(i64),
    LimitReached,
}

/// Subscriptions repository.
#[derive(Clone)]
pub struct SubscriptionDb {
    pool: SqlitePool,
}

fn now() -> i64 {
    Utc::now().timestamp()
}

impl SubscriptionDb {
    /// Create tables (compatible with the v0.2 `subscriptions` / `schedule_snapshots`).
    pub async fn open(pool: SqlitePool) -> Result<Self> {
        let statements = [
            "CREATE TABLE IF NOT EXISTS subscriptions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL,
                chat_id INTEGER NOT NULL,
                group_name TEXT NOT NULL,
                created_at TEXT DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(user_id, group_name)
            )",
            "CREATE INDEX IF NOT EXISTS idx_subscriptions_group ON subscriptions(group_name)",
            "CREATE TABLE IF NOT EXISTS address_subscriptions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL,
                chat_id INTEGER NOT NULL,
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                house TEXT NOT NULL,
                created_at TEXT DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(user_id, city, street, house)
            )",
            "CREATE TABLE IF NOT EXISTS schedule_snapshots (
                group_name TEXT PRIMARY KEY,
                data       TEXT NOT NULL,
                saved_at   INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS address_snapshots (
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                house TEXT NOT NULL,
                data TEXT NOT NULL,
                saved_at INTEGER NOT NULL,
                PRIMARY KEY (city, street, house)
            )",
            "CREATE TABLE IF NOT EXISTS group_missing (
                group_name TEXT PRIMARY KEY,
                since INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS stale_group_notices (
                user_id INTEGER NOT NULL,
                group_name TEXT NOT NULL,
                notified_at INTEGER NOT NULL,
                PRIMARY KEY (user_id, group_name)
            )",
        ];
        for sql in statements {
            sqlx::query(sql).execute(&pool).await?;
        }
        let db = Self { pool };
        db.drop_orphan_address_snapshots().await?;
        Ok(db)
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    // ── group subscriptions ─────────────────────────────────────────────────

    pub async fn user_groups(&self, user_id: i64) -> Result<Vec<String>> {
        let rows =
            sqlx::query("SELECT group_name FROM subscriptions WHERE user_id = ? ORDER BY id")
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
        let mut groups: Vec<String> = rows.iter().map(|r| r.get("group_name")).collect();
        crate::groups::sort_groups(&mut groups);
        Ok(groups)
    }

    pub async fn subscribe_group(&self, user_id: i64, chat_id: i64, group: &str) -> Result<bool> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO subscriptions (user_id, chat_id, group_name) VALUES (?, ?, ?)",
        )
        .bind(user_id)
        .bind(chat_id)
        .bind(group)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn unsubscribe_group(&self, user_id: i64, group: &str) -> Result<bool> {
        let r = sqlx::query("DELETE FROM subscriptions WHERE user_id = ? AND group_name = ?")
            .bind(user_id)
            .bind(group)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// `(user_id, chat_id)` of group subscribers.
    pub async fn group_subscribers(&self, group: &str) -> Result<Vec<(i64, i64)>> {
        let rows = sqlx::query("SELECT user_id, chat_id FROM subscriptions WHERE group_name = ?")
            .bind(group)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("user_id"), r.get("chat_id")))
            .collect())
    }

    /// Distinct groups anyone is subscribed to.
    pub async fn subscribed_groups(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT DISTINCT group_name FROM subscriptions")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get("group_name")).collect())
    }

    // ── address subscriptions ───────────────────────────────────────────────

    fn row_to_address(r: &sqlx::sqlite::SqliteRow) -> AddressSub {
        AddressSub {
            id: r.get("id"),
            user_id: r.get("user_id"),
            chat_id: r.get("chat_id"),
            key: AddressKey {
                city: r.get("city"),
                street: r.get("street"),
                house: r.get("house"),
            },
        }
    }

    pub async fn user_addresses(&self, user_id: i64) -> Result<Vec<AddressSub>> {
        let rows = sqlx::query("SELECT * FROM address_subscriptions WHERE user_id = ? ORDER BY id")
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(Self::row_to_address).collect())
    }

    pub async fn all_addresses(&self) -> Result<Vec<AddressSub>> {
        let rows = sqlx::query("SELECT * FROM address_subscriptions ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(Self::row_to_address).collect())
    }

    pub async fn address_sub(&self, id: i64) -> Result<Option<AddressSub>> {
        let row = sqlx::query("SELECT * FROM address_subscriptions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(Self::row_to_address))
    }

    pub async fn find_address_sub(
        &self,
        user_id: i64,
        key: &AddressKey,
    ) -> Result<Option<AddressSub>> {
        let row = sqlx::query("SELECT * FROM address_subscriptions WHERE user_id = ? AND city = ? AND street = ? AND house = ?")
            .bind(user_id)
            .bind(&key.city)
            .bind(&key.street)
            .bind(&key.house)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(Self::row_to_address))
    }

    pub async fn subscribe_address(
        &self,
        user_id: i64,
        chat_id: i64,
        key: &AddressKey,
    ) -> Result<AddAddress> {
        if let Some(existing) = self.find_address_sub(user_id, key).await? {
            return Ok(AddAddress::AlreadyExists(existing.id));
        }
        let count: i64 =
            sqlx::query("SELECT COUNT(*) AS n FROM address_subscriptions WHERE user_id = ?")
                .bind(user_id)
                .fetch_one(&self.pool)
                .await?
                .get("n");
        if count >= MAX_ADDRESSES_PER_USER {
            return Ok(AddAddress::LimitReached);
        }
        let r = sqlx::query("INSERT INTO address_subscriptions (user_id, chat_id, city, street, house) VALUES (?, ?, ?, ?, ?)")
            .bind(user_id)
            .bind(chat_id)
            .bind(&key.city)
            .bind(&key.street)
            .bind(&key.house)
            .execute(&self.pool)
            .await?;
        Ok(AddAddress::Added(r.last_insert_rowid()))
    }

    /// Remove an address subscription owned by `user_id`.
    pub async fn unsubscribe_address(&self, user_id: i64, id: i64) -> Result<bool> {
        let r = sqlx::query("DELETE FROM address_subscriptions WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        self.drop_orphan_address_snapshots().await?;
        Ok(r.rows_affected() > 0)
    }

    /// Forget snapshots of addresses nobody is subscribed to, so a later
    /// re-subscription never compares against months-old data.
    pub async fn drop_orphan_address_snapshots(&self) -> Result<u64> {
        Ok(sqlx::query(
            "DELETE FROM address_snapshots WHERE NOT EXISTS (
                SELECT 1 FROM address_subscriptions a
                WHERE a.city = address_snapshots.city AND a.street = address_snapshots.street
                  AND a.house = address_snapshots.house)",
        )
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Distinct `(city, street)` pairs with address subscriptions.
    pub async fn watched_streets(&self) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query(
            "SELECT DISTINCT city, street FROM address_subscriptions ORDER BY city, street",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("city"), r.get("street")))
            .collect())
    }

    /// Drop everything for a chat (bot blocked / user deactivated).
    pub async fn remove_chat(&self, chat_id: i64) -> Result<u64> {
        let a = sqlx::query("DELETE FROM subscriptions WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        let b = sqlx::query("DELETE FROM address_subscriptions WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        self.drop_orphan_address_snapshots().await?;
        Ok(a + b)
    }

    /// Total counts (users, group subs, address subs) for /status.
    pub async fn counts(&self) -> Result<(i64, i64, i64)> {
        let users: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM (SELECT user_id FROM subscriptions UNION SELECT user_id FROM address_subscriptions)",
        )
        .fetch_one(&self.pool)
        .await?
        .get("n");
        let groups: i64 = sqlx::query("SELECT COUNT(*) AS n FROM subscriptions")
            .fetch_one(&self.pool)
            .await?
            .get("n");
        let addresses: i64 = sqlx::query("SELECT COUNT(*) AS n FROM address_subscriptions")
            .fetch_one(&self.pool)
            .await?
            .get("n");
        Ok((users, groups, addresses))
    }

    // ── snapshots ───────────────────────────────────────────────────────────

    /// Saved schedules and the newest `saved_at` (0 when empty).
    pub async fn load_schedule_snapshot(&self) -> Result<(HashMap<String, ScheduleData>, i64)> {
        let rows = sqlx::query("SELECT group_name, data, saved_at FROM schedule_snapshots")
            .fetch_all(&self.pool)
            .await?;
        let mut map = HashMap::new();
        let mut newest = 0i64;
        for row in rows {
            let group: String = row.get("group_name");
            let data: String = row.get("data");
            newest = newest.max(row.get::<i64, _>("saved_at"));
            match serde_json::from_str::<ScheduleData>(&data) {
                Ok(sd) => {
                    map.insert(group, sd);
                }
                Err(e) => tracing::warn!("Bad snapshot for {}: {}", group, e),
            }
        }
        Ok((map, newest))
    }

    /// Mark the snapshot as confirmed in sync with the store right now.
    pub async fn touch_schedule_snapshot(&self) -> Result<()> {
        sqlx::query("UPDATE schedule_snapshots SET saved_at = ?")
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Replace the snapshot with the current schedules.
    pub async fn save_schedule_snapshot(
        &self,
        schedules: &HashMap<String, ScheduleData>,
    ) -> Result<()> {
        let ts = now();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM schedule_snapshots")
            .execute(&mut *tx)
            .await?;
        for (group, data) in schedules {
            sqlx::query(
                "INSERT INTO schedule_snapshots (group_name, data, saved_at) VALUES (?, ?, ?)",
            )
            .bind(group)
            .bind(serde_json::to_string(data)?)
            .bind(ts)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn address_snapshot(&self, key: &AddressKey) -> Result<Option<HouseInfo>> {
        let row = sqlx::query(
            "SELECT data FROM address_snapshots WHERE city = ? AND street = ? AND house = ?",
        )
        .bind(&key.city)
        .bind(&key.street)
        .bind(&key.house)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|r| serde_json::from_str(&r.get::<String, _>("data")).ok()))
    }

    pub async fn save_address_snapshot(&self, key: &AddressKey, house: &HouseInfo) -> Result<()> {
        sqlx::query(
            "INSERT INTO address_snapshots (city, street, house, data, saved_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(city, street, house) DO UPDATE SET data = excluded.data, saved_at = excluded.saved_at",
        )
        .bind(&key.city)
        .bind(&key.street)
        .bind(&key.house)
        .bind(serde_json::to_string(house)?)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Move WAL content into the main file (non-blocking), so copying just the
    /// `.db` file gives an almost up-to-date backup.
    pub async fn checkpoint(&self) -> Result<()> {
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ── vanished groups ─────────────────────────────────────────────────────

    /// Track since when subscribed groups are missing. Returns group -> missing-since.
    pub async fn track_missing_groups(&self, missing: &[String]) -> Result<HashMap<String, i64>> {
        let ts = now();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing: Vec<(String, i64)> =
            sqlx::query("SELECT group_name, since FROM group_missing")
                .fetch_all(&mut *tx)
                .await?
                .iter()
                .map(|r| (r.get("group_name"), r.get("since")))
                .collect();
        for (g, _) in &existing {
            if !missing.contains(g) {
                sqlx::query("DELETE FROM group_missing WHERE group_name = ?")
                    .bind(g)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for g in missing {
            sqlx::query("INSERT OR IGNORE INTO group_missing (group_name, since) VALUES (?, ?)")
                .bind(g)
                .bind(ts)
                .execute(&mut *tx)
                .await?;
        }
        let rows = sqlx::query("SELECT group_name, since FROM group_missing")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("group_name"), r.get("since")))
            .collect())
    }

    /// Whether the vanished-group notice was already delivered.
    pub async fn stale_notice_sent(&self, user_id: i64, group: &str) -> Result<bool> {
        Ok(
            sqlx::query("SELECT 1 FROM stale_group_notices WHERE user_id = ? AND group_name = ?")
                .bind(user_id)
                .bind(group)
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }

    /// Record a vanished-group notice; returns false if it was already sent.
    pub async fn claim_stale_notice(&self, user_id: i64, group: &str) -> Result<bool> {
        let r = sqlx::query("INSERT OR IGNORE INTO stale_group_notices (user_id, group_name, notified_at) VALUES (?, ?, ?)")
            .bind(user_id)
            .bind(group)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn db() -> SubscriptionDb {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        SubscriptionDb::open(pool).await.unwrap()
    }

    #[tokio::test]
    async fn group_and_address_subscriptions() {
        let db = db().await;
        assert!(db.subscribe_group(1, 1, "GPV3.2").await.unwrap());
        assert!(!db.subscribe_group(1, 1, "GPV3.2").await.unwrap());
        db.subscribe_group(1, 1, "GPV10.1").await.unwrap();
        db.subscribe_group(1, 1, "GPV2.1").await.unwrap();
        assert_eq!(
            db.user_groups(1).await.unwrap(),
            vec!["GPV2.1", "GPV3.2", "GPV10.1"]
        );
        assert!(db.unsubscribe_group(1, "GPV3.2").await.unwrap());

        let key = AddressKey::new("м. Дніпро", "вул. Конотопська", "27");
        let AddAddress::Added(id) = db.subscribe_address(1, 1, &key).await.unwrap() else {
            panic!()
        };
        assert_eq!(
            db.subscribe_address(1, 1, &key).await.unwrap(),
            AddAddress::AlreadyExists(id)
        );
        assert_eq!(db.watched_streets().await.unwrap().len(), 1);
        assert!(
            !db.unsubscribe_address(2, id).await.unwrap(),
            "other users cannot delete"
        );
        assert!(db.unsubscribe_address(1, id).await.unwrap());

        db.subscribe_address(5, 5, &key).await.unwrap();
        db.subscribe_group(5, 5, "GPV1.1").await.unwrap();
        assert_eq!(db.remove_chat(5).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn orphan_address_snapshots_are_dropped() {
        let db = db().await;
        let key = AddressKey::new("м. X", "вул. Y", "1");
        let AddAddress::Added(id) = db.subscribe_address(1, 1, &key).await.unwrap() else {
            panic!()
        };
        db.save_address_snapshot(&key, &HouseInfo::default())
            .await
            .unwrap();
        assert!(db.address_snapshot(&key).await.unwrap().is_some());
        db.unsubscribe_address(1, id).await.unwrap();
        assert!(
            db.address_snapshot(&key).await.unwrap().is_none(),
            "no stale snapshot for a later re-subscription"
        );
    }

    #[tokio::test]
    async fn touching_refreshes_snapshot_age() {
        let db = db().await;
        let day = crate::model::DaySchedule::from_fact(1795989600, &serde_json::json!({"1": "no"}));
        let data = ScheduleData {
            address: None,
            group: "GPV1.1".into(),
            group_name: "Черга 1.1".into(),
            update_time: String::new(),
            fetched_at: Utc::now(),
            schedules: HashMap::from([(day.date.clone(), day)]),
        };
        db.save_schedule_snapshot(&HashMap::from([("GPV1.1".to_string(), data)]))
            .await
            .unwrap();
        sqlx::query("UPDATE schedule_snapshots SET saved_at = 1")
            .execute(db.pool())
            .await
            .unwrap();
        assert_eq!(db.load_schedule_snapshot().await.unwrap().1, 1);
        db.touch_schedule_snapshot().await.unwrap();
        let (map, saved_at) = db.load_schedule_snapshot().await.unwrap();
        assert_eq!(map.len(), 1);
        assert!(Utc::now().timestamp() - saved_at < 5);
    }

    #[tokio::test]
    async fn stale_tracking() {
        let db = db().await;
        let since = db.track_missing_groups(&["GPV3.2".into()]).await.unwrap();
        assert!(since.contains_key("GPV3.2"));
        let since2 = db.track_missing_groups(&["GPV3.2".into()]).await.unwrap();
        assert_eq!(since["GPV3.2"], since2["GPV3.2"]);
        assert!(db.track_missing_groups(&[]).await.unwrap().is_empty());
        assert!(db.claim_stale_notice(1, "GPV3.2").await.unwrap());
        assert!(!db.claim_stale_notice(1, "GPV3.2").await.unwrap());
    }
}
