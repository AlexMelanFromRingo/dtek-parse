# Data sources & shared store

## Choosing the mode

| `DTEK_SOURCE` | `SCHEDULE_DB_URL` | Behaviour |
|---------------|-------------------|-----------|
| unset / `direct` | unset | Bot polls DTEK itself, store tables live in its own `DATABASE_URL` file |
| `direct` | set | Bot polls DTEK and writes into the shared file — other bots can read it |
| `db` (or unset) | set | Bot only reads the shared file; address lookups are queued for the producer |

`SCHEDULE_DB_URL` alone (no `DTEK_SOURCE`) means `db` — the behaviour of v0.2.

A producer **lease** in the store guarantees that only one process polls DTEK per
store, even if two producers are configured by mistake: the second one waits.

## Examples

### One Telegram bot on the host (standalone)

```dotenv
TELOXIDE_TOKEN=...
DATABASE_URL=sqlite:dtek_bot.db?mode=rwc
```

### Worker + both bots

```bash
SCHEDULE_DB_URL=sqlite:/data/schedules.db ./dtek-schedule-service

DTEK_SOURCE=db SCHEDULE_DB_URL=sqlite:/data/schedules.db \
TELOXIDE_TOKEN=... DATABASE_URL=sqlite:/data/tg.db ./dtek-telegram-bot

DTEK_SOURCE=db SCHEDULE_DB_URL=sqlite:/data/schedules.db \
DISCORD_TOKEN=... DATABASE_URL=sqlite:/data/ds.db ./dtek-discord-bot
```

### Telegram bot is the source of truth for the Discord bot

```bash
# TG bot polls DTEK and stores data in its own DB
TELOXIDE_TOKEN=... DATABASE_URL=sqlite:/data/tg.db ./dtek-telegram-bot

# DS bot reads the TG bot's DB
DTEK_SOURCE=db SCHEDULE_DB_URL=sqlite:/data/tg.db \
DISCORD_TOKEN=... DATABASE_URL=sqlite:/data/ds.db ./dtek-discord-bot
```

## Store schema

```sql
schedules       (group_name PK, data JSON ScheduleData, updated_at)
store_meta      (key PK, value, updated_at)   -- fact_update, schedules_version,
                                              -- group_names, streets, cek_text,
                                              -- producer_lease, last_error, ...
street_houses   (city, street, data JSON StreetHouses, fetched_at)
street_errors   (city, street, error, at)
street_requests (city, street, requested_at)  -- on-demand lookups from bots
street_watch    (consumer, city, street, updated_at) -- streets with address subscriptions
```

All processes open the file in WAL mode with a busy timeout, so readers never block
the producer.
