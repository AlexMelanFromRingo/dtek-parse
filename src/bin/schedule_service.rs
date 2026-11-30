//! DTEK Schedule Service (worker)
//!
//! The single process that talks to the DTEK website and keeps the shared SQLite store
//! up to date for any number of bots running with `DTEK_SOURCE=db`:
//! - schedules of all groups (full page reload + cheap `checkDisconUpdate` polls),
//! - street catalog for address search,
//! - houses / groups / emergency-outage info for streets bots ask for or watch.
//!
//! Environment variables:
//! - SCHEDULE_DB_URL: store path (default: sqlite:schedules.db?mode=rwc)
//! - SCHEDULE_REFRESH_MINUTES (fallback CACHE_DURATION_MINUTES, default 30)
//! - UPDATE_CHECK_MINUTES (default 5), ADDRESS_REFRESH_MINUTES (default 10)

use dtek_parse::producer::{ProducerConfig, run_producer};
use dtek_parse::store::Store;
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::info;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dtek_parse::init_logging("info,dtek_schedule_service=info,dtek_parse=info,sqlx=warn");

    let db_url = std::env::var("SCHEDULE_DB_URL")
        .unwrap_or_else(|_| "sqlite:schedules.db?mode=rwc".to_string());
    info!(
        "Starting DTEK Schedule Service v{} — store {}",
        env!("CARGO_PKG_VERSION"),
        db_url
    );

    let store = Store::open(&db_url).await?;
    let cfg = ProducerConfig::from_env("schedule-service");
    let producer = tokio::spawn(run_producer(store, cfg, Arc::new(Notify::new())));

    tokio::select! {
        _ = producer => {}
        _ = tokio::signal::ctrl_c() => info!("Shutting down"),
    }
    Ok(())
}
