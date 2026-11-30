# dtek-discord-bot

Discord bot with the same data and subscription model as the Telegram bot.
Notifications are sent as direct messages.

## Slash commands

| Command | Description |
|---------|-------------|
| `/dtek` | Group picker (select menus, any number of groups) |
| `/dtek_група <черга>` | Schedule of a group (autocomplete) |
| `/dtek_адреса <місто> <вулиця> <будинок>` | Address lookup with autocomplete on every field: group(s), emergency outage info, schedule, subscribe button |
| `/dtek_підписки` | Subscription editor (ephemeral): remove groups / addresses |
| `/dtek_встановити <черга>` | Subscribe to a group |
| `/dtek_моя` | Schedules for all subscriptions |
| `/dtek_статус` | Data source and freshness |
| `/dtek_очистити` | Ask the producer for an immediate refresh (admins only) |

House autocomplete answers from the store within Discord's 3-second limit and queues
a refresh of the street in the background.

## Local database

Same tables as the Telegram bot (`subscriptions`, `address_subscriptions`, snapshots).
v0.2 favourites from `user_groups` are migrated into group subscriptions on start.

## Running

```bash
DISCORD_TOKEN=MTI3... DATABASE_URL=sqlite:ds_bot.db ./dtek-discord-bot
```
