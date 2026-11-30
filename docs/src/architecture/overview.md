# Architecture Overview

Only one component ever talks to the DTEK website — the **producer**. It writes
everything into a SQLite **store**; bots read the store. The producer runs either
inside `dtek-schedule-service` or inside a bot started with `DTEK_SOURCE=direct`.

```
                 ┌──────────────────────── producer ─────────────────────────┐
DTEK website ◀──▶│ full page every 30 min · checkDisconUpdate every 5 min    │
 (curl session)  │ getHomeNum for requested / watched streets                │
                 └──────────────────────────────┬────────────────────────────┘
                                                ▼
                                   store (SQLite, WAL mode)
             schedules · group names · street catalog · street_houses
             street_requests (queue) · street_watch · producer lease
                                                ▲
                         reads + queues address lookups (no HTTP)
                                                │
                     ┌──────────────┐    ┌──────────────┐
                     │ Telegram bot │    │ Discord bot  │
                     └──────┬───────┘    └──────┬───────┘
                      own DB: subscriptions, snapshots for change detection
```

## Data the site provides

| Data | Where it comes from | Requests |
|------|--------------------|----------|
| Schedules of **all** groups | `DisconSchedule.fact` in the page HTML | 1 per refresh |
| Group display names (`Черга 14.1`, `ЦЕК 2.1`) | `DisconSchedule.preset.sch_names` | same |
| Settlements → streets (names only) | `DisconSchedule.streets` | same |
| Houses of a street, their groups, emergency outage text | AJAX `getHomeNum(city, street)` | 1 per street |
| "Has the schedule changed?" | AJAX `checkDisconUpdate(update)` | tiny, every 5 min |

Houses and their groups are **not** in the page — the site itself asks for them
street by street. The producer therefore fetches only streets somebody searched
for or subscribed to, and caches the answer in `street_houses`.

## Deployment modes

| Mode | Telegram bot | Discord bot | Who polls DTEK |
|------|--------------|-------------|----------------|
| Standalone | `direct` | `direct` (separate DB) | each bot for itself |
| Worker | `db` + `SCHEDULE_DB_URL` | `db` + same URL | `dtek-schedule-service` |
| TG as source of truth | `direct` + `SCHEDULE_DB_URL=X` (or its own DB) | `db` + `SCHEDULE_DB_URL=X` | the Telegram bot |

See [Data sources & shared store](shared-db.md) for configuration examples.

## Change detection

Each bot keeps its own snapshots (`schedule_snapshots`, `address_snapshots`) and
compares them with the store every minute:

- **Schedules** — a notification lists only days from today onwards that are new
  (e.g. tomorrow got published) or changed. DTEK dropping yesterday at midnight is
  not a change.
- **Addresses** — group(s) of the house, outage reason, start and estimated
  restoration time. The "Дата оновлення інформації" timestamp is excluded, so a
  refresh that only bumps that time never pings anyone.
- **Vanished groups** — when a subscribed group has been missing from a fresh
  schedule for `STALE_GROUP_GRACE_MINUTES`, each subscriber gets one notice
  suggesting an address subscription or a new group.
