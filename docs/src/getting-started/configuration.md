# Configuration

All configuration is done via environment variables. A `.env` file in the working
directory (or a parent directory) is loaded automatically.

## Data source (both bots)

| Variable | Default | Description |
|----------|---------|-------------|
| `DTEK_SOURCE` | `direct` (`db` if only `SCHEDULE_DB_URL` is set) | `direct`: poll DTEK in-process; `db`: read the shared store |
| `SCHEDULE_DB_URL` | *(not set)* | Shared store. In `direct` mode the bot writes here, otherwise into `DATABASE_URL` |

## Producer timings (`direct` bots and `dtek-schedule-service`)

| Variable | Default | Description |
|----------|---------|-------------|
| `SCHEDULE_REFRESH_MINUTES` | `CACHE_DURATION_MINUTES` or `30` | Full page reload (schedules, street catalog, session) |
| `UPDATE_CHECK_MINUTES` | `5` | Cheap `checkDisconUpdate` poll between full reloads |
| `ADDRESS_REFRESH_MINUTES` | `10` | Refresh of streets with address subscriptions |
| `DTEK_PROXY` | `direct` | Routes to the DTEK site, tried in order: `pool` (free proxy pool), proxy URLs (`socks5h://127.0.0.1:1080`, `http://user:pass@host:port`), `direct`. Needed on servers outside Ukraine: since late Dec 2026 the site refuses foreign / datacenter IPs |
| `DTEK_PROXY_SOURCES` | proxifly, proxyscrape, geonode (UA lists) | Comma-separated proxy list URLs for `pool` (plain `scheme://ip:port` lines or the geonode JSON API) |
| `DTEK_PROXY_COUNTRY` | `UA` | Exit country required for `pool` proxies (checked via Cloudflare's `/cdn-cgi/trace`) |
| `DTEK_CURL` | auto-detected | curl-impersonate wrapper (e.g. `./curl-impersonate/curl_chrome154`); plain curl is blocked by the site |

## Telegram bot

| Variable | Default | Description |
|----------|---------|-------------|
| `TELOXIDE_TOKEN` | **required** | Bot token from [@BotFather](https://t.me/BotFather) |
| `DATABASE_URL` | `sqlite:dtek_bot.db?mode=rwc` | Subscriptions, snapshots (and the store in standalone mode) |
| `STALE_GROUP_GRACE_MINUTES` | `30` | How long a subscribed group must be missing before its subscribers get the one-time notice |

## Discord bot

| Variable | Default | Description |
|----------|---------|-------------|
| `DISCORD_TOKEN` | **required** | Bot token from the [Developer Portal](https://discord.com/developers/applications) |
| `DATABASE_URL` | `sqlite:discord_bot.db?mode=rwc` | Subscriptions and snapshots |
| `STALE_GROUP_GRACE_MINUTES` | `30` | As above |

## Schedule service

| Variable | Default | Description |
|----------|---------|-------------|
| `SCHEDULE_DB_URL` | `sqlite:schedules.db?mode=rwc` | Store written by the service |

## Logging

`RUST_LOG` (e.g. `info,dtek_parse=debug`) overrides the default log filter.
