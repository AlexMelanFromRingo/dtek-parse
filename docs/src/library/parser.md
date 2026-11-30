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

All requests go through the `curl` binary ([`DtekSession`]) sharing one cookie jar:
Incapsula lets plain curl through but blocks clients that claim to be a browser
without a matching TLS fingerprint.

1. curl-impersonate if installed, otherwise standard curl.
2. Warmup HEAD request for cookies (only when the jar is empty) → GET → the page must
   be ≥ 10 KB and contain `DisconSchedule.fact`. Up to 8 attempts with back-off.
3. AJAX calls send the page's CSRF token; a non-JSON answer re-establishes the session once.
4. With the `browser` feature, headless Chrome is the last resort for the page load.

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
