# DTEKParser

The main struct for interacting with the DTEK website.

```rust
pub struct DTEKParser { /* private */ }
```

## Constructor

```rust
pub fn new() -> anyhow::Result<Self>
```

Creates an HTTP client with cookie storage and a 30-second timeout.
Returns an error only if the `reqwest` client fails to build (extremely rare).

## Methods

### `get_all_schedules`

```rust
pub fn get_all_schedules(&mut self) -> anyhow::Result<HashMap<String, ScheduleData>>
```

Fetches schedules for **all groups** in a single HTTP request. This is the
primary method used by both bots.

Returns a map of `group_name → ScheduleData`.

---

### `get_group_schedule`

```rust
pub fn get_group_schedule(&mut self, group: &str) -> anyhow::Result<ScheduleData>
```

Fetches the schedule for a single group. Makes one HTTP request.
Prefer `get_all_schedules()` when you need more than one group.

---

### `list_groups`

```rust
pub fn list_groups(&mut self) -> anyhow::Result<Vec<String>>
```

Returns a sorted list of all available group names (e.g. `["GPV1.1", "GPV1.2", ...]`).

---

### `list_cities`

```rust
pub fn list_cities(&mut self) -> anyhow::Result<Vec<String>>
```

Returns sorted city names from the DTEK street directory.

---

### `list_streets`

```rust
pub fn list_streets(&mut self, city: &str) -> anyhow::Result<Vec<String>>
```

Returns sorted street names for the given city.

---

### `find_address_group`

```rust
pub fn find_address_group(
    &mut self,
    city: &str,
    street: &str,
    house_num: &str,
) -> anyhow::Result<String>
```

Resolves a postal address to an outage group via DTEK's AJAX endpoint.

---

### `get_outage_info`

```rust
pub fn get_outage_info(
    &mut self,
    city: &str,
    street: &str,
    house_num: &str,
) -> anyhow::Result<ScheduleData>
```

Combines address lookup + schedule fetch in one call.
The returned `ScheduleData` has the `address` field set.

### `get_street_houses`

```rust
pub fn get_street_houses(&mut self, city: &str, street: &str) -> anyhow::Result<StreetHouses>
```

All houses of a street with their groups and emergency outage info (AJAX `getHomeNum`).

## HTTP fetch strategy

All requests go through a curl binary ([`DtekSession`]) sharing one cookie jar.
Imperva classifies clients by TLS/HTTP2 fingerprint (since December 2026): plain curl
gets `403`, a Chrome fingerprint passes. `detect_curl()` picks, in order:

1. `DTEK_CURL` (path to a curl-impersonate wrapper such as `curl_chrome154`);
2. the newest `curl_chromeN` in `./curl-impersonate/` (next to the executable or in the
   working directory), `/usr/local/bin`, `/usr/bin`, `/opt/curl-impersonate`;
3. plain `curl` (logged as a warning — currently blocked).

Page load: warmup request when the cookie jar is empty (Imperva answers with a small
challenge and sets `incap_ses`), then GET; the page must be ≥ 10 KB and contain
`DisconSchedule.fact`. Up to 4 attempts. AJAX calls send the page's CSRF token; a
non-JSON answer re-establishes the session once.

**Routes.** Since late December 2026 the shutdown sites also refuse foreign /
datacenter IPs. `DTEK_PROXY` lists routes ([`Route`]) tried in order — proxy URLs
passed to curl's `--proxy`, and `direct`. A dead proxy (curl exit 5/7/97) is skipped
at once; the route that loads the page is kept for the session's AJAX calls, and
switching routes starts a new cookie jar (Imperva cookies are tied to the IP).

**Free proxy pool.** The `pool` route ([`crate::proxy_pool`]) expands to the best
proxies of a self-refreshing pool: every 3 h, or when fewer than 4 healthy proxies are
left, it downloads public lists of Ukrainian proxies, probes every candidate with a tiny
request to Cloudflare's `/cdn-cgi/trace` (alive? exit country?) — the DTEK site is never
used for probing — and keeps the 40 fastest. Proxies are ranked by real results on the
DTEK site; two failures in a row drop one. Up to 6 pool proxies are tried per page load.

**Backoff.** A failed page load pauses the session for 2, 4, 8, … minutes (max 60).
During the pause every call returns [`SiteUnavailable`] without any network request;
the producer publishes the pause end as `store_meta.site_retry_at`, and bots show a
staleness warning instead of waiting.

With the `browser` feature, headless Chrome is an extra fallback for the page load.

## Usage in async code

Everything is blocking; wrap calls in `spawn_blocking`:

```rust
let schedules = tokio::task::spawn_blocking(|| {
    let mut parser = DTEKParser::new()?;
    parser.get_all_schedules()
})
.await??;
```

Bots should not use `DTEKParser` directly — use `client::DataClient`, which goes
through the store and the producer.
