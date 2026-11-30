# dtek-cli

Command-line tool for one-off lookups. Every call loads the DTEK page once (no cache).

| Command | Description |
|---------|-------------|
| `list-groups` | Groups in the current schedule |
| `group <GROUP>` | Schedule of a group (`GPV14.1` or `14.1`), `--outages-only` for merged outage ranges |
| `all-groups` | Summary of all groups (one HTTP request) |
| `address <CITY> <STREET> [HOUSE]` | Fuzzy address lookup: without HOUSE lists houses with their groups, with HOUSE prints the address card (emergency outage info) and the schedule |
| `list-cities [-f FILTER]` | Settlements |
| `list-streets <CITY> [-f FILTER]` | Streets of a settlement |
| `test-bypass` | curl / curl-impersonate diagnostics and a test page load |

```bash
./dtek-cli group 14.1
./dtek-cli address "Дніпро" "конотопська" "29а"
./dtek-cli address "Дніпро" "Конотопська"
```
