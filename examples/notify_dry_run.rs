//! Dry run of the notifier against existing databases (prints instead of sending).
//! Usage: DTEK_SOURCE=db SCHEDULE_DB_URL=sqlite:store.db cargo run --example notify_dry_run -- sqlite:bot.db
use dtek_parse::client::{DataClient, DataConfig};
use dtek_parse::notify::Notifier;
use dtek_parse::render::Plain;
use dtek_parse::store::connect_sqlite;
use dtek_parse::subs::SubscriptionDb;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dtek_parse::init_logging("warn,dtek_parse=info");
    let bot_url = std::env::args().nth(1).expect("bot DB url");
    let data = DataClient::start(DataConfig::from_env(&bot_url, "dry-run")?).await?;
    let subs = SubscriptionDb::open(connect_sqlite(&bot_url, 2).await?).await?;
    let notifier = Notifier::new(data, subs, "dry-run");
    for round in 1..=2 {
        let out = notifier.tick(&Plain).await?;
        for o in &out {
            notifier.confirm(o).await?; // pretend delivered
        }
        println!("=== round {}: {} messages", round, out.len());
        for o in out.iter().take(3) {
            println!("--- to chat {} {:?}\n{}\n", o.chat_id, o.kind, o.text);
        }
        if out.len() > 3 {
            let mut chats: Vec<i64> = out.iter().map(|o| o.chat_id).collect();
            chats.dedup();
            println!("... and {} more (chats: {})", out.len() - 3, chats.len());
        }
    }
    Ok(())
}
