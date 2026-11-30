# dtek-telegram-bot

Telegram bot for outage schedules, address lookup and notifications.

## Commands

| Command | Description |
|---------|-------------|
| `/start` | Main menu |
| `/groups` | Group grid (natural order, paginated for any number of groups) |
| `/address [Місто, Вулиця, Будинок]` | Address lookup: group(s) of the house, emergency outage and estimated restoration time, schedule |
| `/my` | Schedules / address cards for all subscriptions |
| `/subs` | Subscription editor: remove groups and addresses, clean up groups DTEK no longer publishes |
| `/status` | Data source, freshness, subscription counts |
| `/subscribe` | (hidden) group toggle grid |
| `/cancel` | (hidden) cancel address search |

In a private chat the bot also understands plain text: a group number (`14.1`),
a full address (`Дніпро, Конотопська, 27`) or a settlement name to start a search.

## Address search flow

1. Settlement — fuzzy search over `DisconSchedule.streets` (apostrophes, `і/и`, prefixes like `м.`/`вул.` are ignored).
2. Street — fuzzy search within the settlement (settlements without streets skip this step).
3. House — buttons (paginated) or typed number (`29а` matches `29/А`).

The card shows what the DTEK site shows in its yellow box. "🔔 Підписатися на адресу"
subscribes to changes of the house's group and outage info, plus schedule changes
of its group.

## Notifications

Checked every minute against the store:

- schedule changes of subscribed groups and of the groups of subscribed addresses
  (one message per chat even if both apply),
- outage started / lifted / updated, or the house moved to another group,
- one-time notice when a subscribed group disappears from DTEK schedules,
  with buttons to subscribe to an address, pick a new group or delete the old one.

Chats that blocked the bot are removed automatically.

## Local database

```sql
subscriptions         (user_id, chat_id, group_name)          -- v0.2 compatible
address_subscriptions (id, user_id, chat_id, city, street, house)
schedule_snapshots    (group_name, data, saved_at)            -- v0.2 compatible
address_snapshots     (city, street, house, data, saved_at)
group_missing         (group_name, since)
stale_group_notices   (user_id, group_name, notified_at)
```

In standalone mode the store tables (see [Data sources](../architecture/shared-db.md))
live in the same file.

## Running

```bash
TELOXIDE_TOKEN=123456:ABC-DEF DATABASE_URL=sqlite:tg_bot.db ./dtek-telegram-bot
```

## Backups

The databases run in SQLite WAL mode: recent writes live in `dtek_bot.db-wal` until
they are checkpointed into `dtek_bot.db`. The bot checkpoints every minute, so a plain
copy of `dtek_bot.db` is at most about a minute behind. For an exact copy of a running bot:

```bash
python3 -c "import sqlite3; s=sqlite3.connect('dtek_bot.db'); d=sqlite3.connect('dtek_bot.backup.db'); s.backup(d); d.close()"
```

or stop the bot and copy `dtek_bot.db`, `dtek_bot.db-wal` and `dtek_bot.db-shm` together.
