//! DTEK Power Outage Schedule Parser
//!
//! Library behind the DTEK CLI, Telegram bot, Discord bot and schedule worker.
//!
//! - [`site`] — talks to the DTEK website (curl session, page parsing, AJAX).
//! - [`model`] — schedule types, Kyiv time helpers and change detection.
//! - [`address`] — per-house outage info, street catalog and fuzzy search.
//! - [`store`] — shared SQLite store written by the producer, read by bots.
//! - [`producer`] — the single component that polls DTEK.
//! - [`proxy_pool`] — self-refreshing pool of free Ukrainian proxies.
//! - [`client`] — data access for bots (`direct` / `db` source modes).
//! - [`subs`], [`notify`], [`render`] — subscriptions, notifications, formatting.
//!
//! # Example
//!
//! ```no_run
//! use dtek_parse::DTEKParser;
//!
//! let mut parser = DTEKParser::new().unwrap();
//! let all = parser.get_all_schedules().unwrap();
//! for (group, data) in &all {
//!     println!("{}: {} days", group, data.schedules.len());
//! }
//! ```

pub mod address;
pub mod client;
pub mod groups;
pub mod model;
pub mod notify;
pub mod producer;
pub mod proxy_pool;
pub mod render;
pub mod site;
pub mod store;
pub mod subs;

pub use model::{DayChange, DaySchedule, HourSchedule, OutageStatus, ScheduleData};
pub use site::{DTEKParser, DtekSession};

/// Read `.env` and initialize logging for a binary (`RUST_LOG` overrides the default).
pub fn init_logging(default_directives: &str) {
    let _ = dotenvy::dotenv();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_directives));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
