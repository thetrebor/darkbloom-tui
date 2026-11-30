# darkbloom-tui

A btop-style terminal dashboard for a Darkbloom inference provider. Replaces the
`console.darkbloom.dev` Machines tab with ~16 MB of RSS instead of a browser tab.

```
 darkbloom  ● online │ ▸ idle │ gemma-4-26b-qat-4bit  gpu 62°C  bal $12.40  today $1.2840
┌ MACHINE ─────────────────┐┌ MEMORY ──────────────────┐┌ TRAFFIC ───────── since start ┐┌ EARNINGS ───────────── 1.2k rows ┐
│     chip Apple M4 Max    ││load  58.3 GB usable      ││ requests 5208                 ││today $1.2840                     │
│   memory 128 GB          ││██████████··············  ││  out tok 667.0k               ││   7 days $8.910                   │
│     warm 3 models        ││   active 46.7 GB         ││   in tok 4.57M                ││  30 days $21.480                  │
│  qwen3.6-35b-a3b, gemma… ││    cache 1.1 GB          ││   cached 1.21M                ││   ledger $24.31 / 1.2k jobs       │
└──────────────────────────┘└──────────────────────────┘└───────────────────────────────┘└───────────────────────────────────┘
┌ RATE — usd/hour · 30 min buckets · last 12h ( peak $0.480/h · now $0.120/h ) ──────────────────────
┌ JOB FEED ───────────────────────────────────────────────────────────────────── 1.2k jobs ┐
│ time      model                        tok in     tok out    usd         kind      │
│ 14:22:41  gemma-4-26b-qat-4bit         123        4          0.00001     inference │
└──────────────────────────────────────────────────────────────────────────────────┘
 updated 14:23:02 (0s) │ Traffic: eligible for coordinator work  │ q quit  ? help
```

## Install

```bash
cd ~/Projects/darkbloom-tui
cargo build --release
ln -sf "$PWD/target/release/darkbloom-tui" ~/.local/bin/darkbloom-tui
```

Requires Rust ≥ 1.88 (the ratatui dependency tree pulls `icu` crates that
declare 1.88). `rustup update stable` if yours is older.

Nothing is configured through this repo: it reads the provider's own state under
`~/.darkbloom/` (or `$HOME/.darkbloom`), so it works as-is for any enrolled
provider machine.

## Keys

| key | action |
|---|---|
| `q` / `Esc` / `Ctrl-C` | quit |
| `?` / `h` | toggle the key hints in the footer |

## Data sources

Everything is local; nothing is scraped and no browser session is needed.

| What | Where | Cadence |
|---|---|---|
| Capacity, models, request/token counters, trust state | `~/.darkbloom/daemon-state.json` (written by the daemon every ~2 s) | 1 s |
| Provider activity (fallback feed only) | `~/.darkbloom/provider.log`, incremental tail | 1 s |
| GPU temperature, fan RPM | `darkbloom fan status` (~60 ms exec) | 15 s |
| Posture prose (serving mode, autopilot, schedule) | `darkbloom status` (~2 s exec) | 120 s |
| Paid job history + balance | `GET api.darkbloom.dev/v1/provider/account-earnings?limit=1000`, bearer token from `~/.darkbloom/auth_token` | 45 s, backs off to 10 min on error |

## The SQLite ledger

`~/.local/share/darkbloom-tui/ledger.sqlite`, one row per paid job, keyed on the
API's `id`.

It exists for one reason: **the earnings endpoint cannot paginate.** It honours
`limit` (capped at 1000) but ignores `offset`, `before_id`, `cursor`, `page`,
`max_id` and `since` — every one of them returns the same newest page. So
"earned today" is only accurate over jobs the dashboard has already seen.

Every 45 s the newest 1000 jobs are re-fetched and merged with
`INSERT … ON CONFLICT(job_id) DO UPDATE`, which is idempotent — re-fetching the
same page costs one transaction and changes nothing. Windows are then computed
in SQL:

- `today` — local calendar day (`date(created_at,'localtime')`)
- `7 days`, `30 days` — rolling, by `julianday` difference
- `all-time (ledger)` — sum of every row ever seen
- rate graph — 24 buckets of 30 minutes over the last 12 h

The tile labelled **all-time** is the API's own `total_micro_usd` for every job
the account has ever served; **ledger** is what this machine has recorded
locally. They differ until the ledger has been running a while, which is
expected and is why both are shown.

Constraints, deliberately: `synchronous=NORMAL`, no WAL (a per-transaction
journal rewrite was writing 4 MB per merge for no benefit), and the whole merge
runs inside one `BEGIN IMMEDIATE`/`COMMIT`. Zero idle CPU, ~16 MB RSS.

## Notes on the provider API

Three behaviours worth knowing before extending this, all verified against the
live endpoint:

1. **`limit` only.** `limit` is honoured, capped at 1000. `offset`, `before_id`,
   `cursor`, `page`, `max_id` and `since` are all silently ignored — they return
   the same newest page. Requesting `limit=5000` yields 1000 rows whose oldest
   timestamp is ~2 days back.
2. **Provider tokens cannot read account endpoints.** `GET /v1/me/providers`
   and `/v1/me/summary` return `403 forbidden — this endpoint requires an
   interactive session; API keys are not accepted`. The bearer token in
   `~/.darkbloom/auth_token` is scoped to `/v1/provider/*`, so anything
   account-wide needs a browser session.
3. **The local `/metrics` endpoint under-reports.** It is reachable on
   `127.0.0.1:8000/metrics` with the `dk-local-…` key from
   `~/.darkbloom/local.json`, but `mlx_server_requests_total` and the token
   counters read 0. Authoritative counters live in `daemon-state.json`.

## Known limits

- **Only this Mac.** `GET /v1/me/providers` — the endpoint behind the console's
  machine list — returns `403 this endpoint requires an interactive session —
  API keys are not accepted`. Provider bearer tokens cannot reach it, so
  account-wide machine rows are not available without a browser session.
- **Ledger backfill is not possible.** Fresh installs start at whatever the API
  still holds (~2 days of traffic on this machine), so `today` is right
  immediately but `30 days` under-reports until the ledger has accumulated.
- Token throughput is not directly exposed. The local `/metrics` endpoint
  (`mlx_server_*`) reports zero for its request and token counters; the working
  numbers come from `daemon-state.json`, which is a since-daemon-start total, not
  a rate. A tok/s gauge would need either a newer provider build or local
  differencing over time.
