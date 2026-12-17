//! Change detection and notification fan-out shared by both bots.
//!
//! Every tick the notifier compares the store with the bot's own snapshots and
//! returns messages to deliver:
//! - schedule changes of a group → group subscribers + addresses currently in that group,
//! - outage info / group changes of a subscribed address (the update timestamp alone
//!   never triggers anything),
//! - a one-time notice when a subscribed group disappears from DTEK schedules.

use crate::address::{AddressKey, HouseInfo, StreetHouses};
use crate::client::DataClient;
use crate::groups;
use crate::model::kyiv_today;
use crate::render::{self, Markup};
use crate::subs::{AddressSub, SubscriptionDb};
use anyhow::Result;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Snapshots older than this are not trusted for "what changed" (bot was down).
const SNAPSHOT_MAX_AGE_SECS: i64 = 6 * 3600;

/// What a notification is about (bots attach buttons based on it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutKind {
    /// Group schedule changed
    Schedule { group: String },
    /// Address outage info changed (subscription id)
    Address { sub_id: i64 },
    /// Subscribed group vanished
    StaleGroup { group: String },
}

/// A message to deliver.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub user_id: i64,
    pub chat_id: i64,
    pub text: String,
    pub kind: OutKind,
}

/// Notifier state.
pub struct Notifier {
    data: Arc<DataClient>,
    subs: SubscriptionDb,
    consumer: String,
    stale_grace: Duration,
    last_version: Mutex<Option<i64>>,
    street_seen: Mutex<HashMap<(String, String), i64>>,
}

impl Notifier {
    /// `consumer` identifies the bot in the shared watch list ("telegram", "discord").
    pub fn new(data: Arc<DataClient>, subs: SubscriptionDb, consumer: &str) -> Self {
        let grace_minutes = std::env::var("STALE_GROUP_GRACE_MINUTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(30);
        Self {
            data,
            subs,
            consumer: consumer.to_string(),
            stale_grace: Duration::from_secs(grace_minutes * 60),
            last_version: Mutex::new(None),
            street_seen: Mutex::new(HashMap::new()),
        }
    }

    /// Publish the streets with address subscriptions so the producer refreshes them.
    pub async fn sync_watch_list(&self) -> Result<()> {
        let streets = self.subs.watched_streets().await?;
        self.data.watch_streets(&self.consumer, &streets).await
    }

    /// Run one detection round. Stages are independent: a failing stage is logged
    /// and retried next tick without discarding what the other stages produced.
    pub async fn tick<M: Markup>(&self, m: &M) -> Result<Vec<Outgoing>> {
        if let Err(e) = self.sync_watch_list().await {
            warn!("Failed to sync watch list: {}", e);
        }
        if let Err(e) = self.data.reload().await {
            warn!("Store reload failed: {}", e);
        }
        let mut out = Vec::new();
        let address_subs = self.subs.all_addresses().await?;
        // Address changes first: they also refresh the snapshots used below.
        match self.address_changes(m, &address_subs).await {
            Ok(v) => out.extend(v),
            Err(e) => warn!("Address change detection failed: {}", e),
        }
        match self.schedule_changes(m, &address_subs).await {
            Ok(v) => out.extend(v),
            Err(e) => warn!("Schedule change detection failed: {}", e),
        }
        match self.stale_groups(m).await {
            Ok(v) => out.extend(v),
            Err(e) => warn!("Vanished group check failed: {}", e),
        }
        if let Err(e) = self.subs.checkpoint().await {
            warn!("WAL checkpoint failed: {}", e);
        }
        Ok(out)
    }

    /// Call after a message was delivered (or permanently failed), so one-time
    /// notices are recorded only when they actually reached the user.
    pub async fn confirm(&self, o: &Outgoing) -> Result<()> {
        if let OutKind::StaleGroup { group } = &o.kind {
            self.subs.claim_stale_notice(o.user_id, group).await?;
        }
        Ok(())
    }

    async fn house_groups(
        &self,
        key: &AddressKey,
        streets: &mut HashMap<(String, String), Option<StreetHouses>>,
    ) -> Vec<String> {
        if let Ok(Some(h)) = self.subs.address_snapshot(key).await {
            return h.groups;
        }
        let entry = streets
            .entry((key.city.clone(), key.street.clone()))
            .or_insert(None);
        if entry.is_none() {
            *entry = self
                .data
                .cached_street(&key.city, &key.street)
                .await
                .ok()
                .flatten();
        }
        entry
            .as_ref()
            .and_then(|sh| {
                sh.find_house(&key.house)
                    .map(|h| sh.houses[h].groups.clone())
            })
            .unwrap_or_default()
    }

    async fn schedule_changes<M: Markup>(
        &self,
        m: &M,
        address_subs: &[AddressSub],
    ) -> Result<Vec<Outgoing>> {
        let current = self.data.schedules().await;
        if current.schedules.is_empty() {
            return Ok(vec![]);
        }
        let mut last = self.last_version.lock().await;
        if *last == Some(current.version) {
            // Nothing new, but the snapshot is still in sync: record that, so its age
            // measures how long this bot was NOT watching, not how long DTEK was quiet.
            self.subs.touch_schedule_snapshot().await?;
            return Ok(vec![]);
        }

        let (previous, saved_at) = self.subs.load_schedule_snapshot().await?;
        let age = Utc::now().timestamp() - saved_at;
        if previous.is_empty() || age > SNAPSHOT_MAX_AGE_SECS {
            // First run, or the bot was down for long: start fresh instead of
            // announcing every upcoming day as "new".
            self.subs.save_schedule_snapshot(&current.schedules).await?;
            *last = Some(current.version);
            info!(
                "Notifier: schedule snapshot (re)initialised ({} groups, previous age {}s)",
                current.schedules.len(),
                age
            );
            return Ok(vec![]);
        }

        let today = kyiv_today();
        let mut street_cache = HashMap::new();
        let mut address_groups: Vec<(&AddressSub, Vec<String>)> = Vec::new();
        for sub in address_subs {
            let g = self.house_groups(&sub.key, &mut street_cache).await;
            address_groups.push((sub, g));
        }

        let mut out = Vec::new();
        let mut groups_sorted: Vec<&String> = current.schedules.keys().collect();
        groups_sorted.sort_by(|a, b| groups::natural_cmp(a, b));
        for group in groups_sorted {
            let data = &current.schedules[group];
            let changes = match previous.get(group) {
                Some(old) => data.changed_days(old, &today),
                None => data
                    .upcoming_days(&today)
                    .iter()
                    .map(|d| (d.date.clone(), crate::model::DayChange::New))
                    .collect(),
            };
            if changes.is_empty() {
                continue;
            }
            info!("Schedule change for {}: {:?}", group, changes);

            // chat -> (user, addresses mentioned)
            let mut recipients: BTreeMap<i64, (i64, Vec<String>)> = BTreeMap::new();
            for (user, chat) in self.subs.group_subscribers(group).await? {
                recipients.entry(chat).or_insert((user, vec![]));
            }
            for (sub, groups_of_house) in &address_groups {
                if groups_of_house.contains(group) {
                    recipients
                        .entry(sub.chat_id)
                        .or_insert((sub.user_id, vec![]))
                        .1
                        .push(sub.key.display());
                }
            }
            let title = groups::display_name(group, &current.group_names);
            for (chat, (user, addresses)) in recipients {
                out.push(Outgoing {
                    user_id: user,
                    chat_id: chat,
                    text: render::render_group_change(
                        m, &title, data, &changes, &addresses, &today,
                    ),
                    kind: OutKind::Schedule {
                        group: group.clone(),
                    },
                });
            }
        }
        // Commit only after everything above succeeded (otherwise retried next tick).
        self.subs.save_schedule_snapshot(&current.schedules).await?;
        *last = Some(current.version);
        Ok(out)
    }

    async fn address_changes<M: Markup>(
        &self,
        m: &M,
        address_subs: &[AddressSub],
    ) -> Result<Vec<Outgoing>> {
        if address_subs.is_empty() {
            return Ok(vec![]);
        }
        let fetch_times = self.data.store().street_fetch_times().await?;
        let mut by_street: BTreeMap<(String, String), Vec<&AddressSub>> = BTreeMap::new();
        for sub in address_subs {
            by_street
                .entry((sub.key.city.clone(), sub.key.street.clone()))
                .or_default()
                .push(sub);
        }

        let cek_text = self.data.cek_text().await;
        let mut out = Vec::new();
        let mut seen = self.street_seen.lock().await;
        for (street_key, subs) in by_street {
            let Some(&fetched_at) = fetch_times.get(&street_key) else {
                continue;
            };
            if seen.get(&street_key) == Some(&fetched_at) {
                continue;
            }
            let Some(street) = self
                .data
                .cached_street(&street_key.0, &street_key.1)
                .await?
            else {
                continue;
            };
            let mut street_ok = true;

            // group subscriptions per address key
            let mut by_key: BTreeMap<AddressKey, Vec<&AddressSub>> = BTreeMap::new();
            for s in subs {
                by_key.entry(s.key.clone()).or_default().push(s);
            }
            for (key, key_subs) in by_key {
                let Some(house_name) = street.find_house(&key.house) else {
                    continue;
                };
                let house: &HouseInfo = &street.houses[house_name];
                let old = match self.subs.address_snapshot(&key).await {
                    Ok(o) => o,
                    Err(e) => {
                        warn!("Snapshot read failed for {}: {}", key.display(), e);
                        street_ok = false;
                        continue;
                    }
                };
                match old {
                    None => {
                        if let Err(e) = self.subs.save_address_snapshot(&key, house).await {
                            warn!("Snapshot save failed for {}: {}", key.display(), e);
                            street_ok = false;
                        }
                    }
                    Some(old) => {
                        let changes = house.changes_from(&old);
                        if changes.is_empty() {
                            continue;
                        }
                        info!("Address change for {}: {:?}", key.display(), changes);
                        if let Err(e) = self.subs.save_address_snapshot(&key, house).await {
                            warn!("Snapshot save failed for {}: {}", key.display(), e);
                            street_ok = false;
                            continue;
                        }
                        let text = render::render_address_change(
                            m,
                            &key,
                            &changes,
                            house,
                            &street.update_timestamp,
                            cek_text.as_deref(),
                        );
                        for s in key_subs {
                            out.push(Outgoing {
                                user_id: s.user_id,
                                chat_id: s.chat_id,
                                text: text.clone(),
                                kind: OutKind::Address { sub_id: s.id },
                            });
                        }
                    }
                }
            }
            if street_ok {
                seen.insert(street_key.clone(), fetched_at);
            }
        }
        // Forget streets nobody watches anymore
        let now = Utc::now().timestamp();
        seen.retain(|k, t| fetch_times.contains_key(k) && now - *t < 7 * 86400);
        Ok(out)
    }

    async fn stale_groups<M: Markup>(&self, m: &M) -> Result<Vec<Outgoing>> {
        let current = self.data.schedules().await;
        // Only judge when we have a healthy, recent schedule
        let fresh = Utc::now().timestamp() - current.checked_at < 3 * 3600;
        if current.schedules.is_empty() || !fresh {
            return Ok(vec![]);
        }
        let missing: Vec<String> = self
            .subs
            .subscribed_groups()
            .await?
            .into_iter()
            .filter(|g| !current.schedules.contains_key(g))
            .collect();
        let since = self.subs.track_missing_groups(&missing).await?;
        let now = Utc::now().timestamp();
        let mut current_groups: Vec<String> = current.schedules.keys().cloned().collect();
        groups::sort_groups(&mut current_groups);

        let mut out = Vec::new();
        for group in missing {
            let Some(&since_ts) = since.get(&group) else {
                continue;
            };
            if now - since_ts < self.stale_grace.as_secs() as i64 {
                continue;
            }
            let title = groups::display_name(&group, &current.group_names);
            for (user, chat) in self.subs.group_subscribers(&group).await? {
                if !self.subs.stale_notice_sent(user, &group).await? {
                    info!("Vanished group notice: {} -> user {}", group, user);
                    out.push(Outgoing {
                        user_id: user,
                        chat_id: chat,
                        text: render::render_stale_group(m, &group, &title, &current_groups),
                        kind: OutKind::StaleGroup {
                            group: group.clone(),
                        },
                    });
                }
            }
        }
        Ok(out)
    }
}
