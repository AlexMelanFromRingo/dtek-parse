# dtek-schedule-service

The worker: the single process that polls the DTEK website and keeps the shared
store up to date for bots running with `DTEK_SOURCE=db`.

## What it does

- Full page load every `SCHEDULE_REFRESH_MINUTES` (default 30): schedules of all
  groups, group names, street catalog, fresh session/CSRF token.
- `checkDisconUpdate` every `UPDATE_CHECK_MINUTES` (default 5): a tiny AJAX call that
  returns new data only when DTEK changed the schedule.
- Serves address lookups queued by bots (`street_requests`, polled every 2 s).
- Refreshes streets with address subscriptions every `ADDRESS_REFRESH_MINUTES`
  (default 10), a couple per tick so interactive lookups are not delayed.

## Running

```bash
SCHEDULE_DB_URL=sqlite:/data/schedules.db ./dtek-schedule-service
```

## Failure handling

- A failed full refresh is logged, stored in `store_meta.last_error` (shown in
  `/status`) and retried after 5 minutes; the store keeps the last good data.
- Failed street lookups are recorded in `street_errors`, so a waiting bot gets the
  error immediately instead of timing out; the street is retried later.
- If another producer already holds the lease for the same store, the service waits.
