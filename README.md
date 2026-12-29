# homedeck

A small self-hosted homelab dashboard in the style of Homepage/Dashy.
One small Rust binary (no runtime needed) serving a static page.

**Widgets**

- **Services**: link tiles in groups, each with a live up/down check and latency
- **Containers**: all Docker containers with state and health, with a filter
- **System**: CPU, memory and disk gauges, load, uptime, temperature
- **Weather**: current conditions and a 5-day forecast from [Open-Meteo](https://open-meteo.com) (no API key)
- **Calendar**: upcoming events from one or more ICS feeds (Google, Nextcloud, iCloud, ...)

## Run

Needs a recent stable Rust toolchain and, for HTTPS targets, the system CA certificates.

```bash
cargo run --release
```

Open http://127.0.0.1:3000. Run it from the project directory (it reads `./public` and `./config`).
On first start `config/config.json` is created from `config.example.json`. Edit it; changes show up
on the next refresh, no restart needed.

Environment variables:

| Variable | Meaning |
| --- | --- |
| `PORT` | Listen port (default `3000`) |
| `HOST` | Listen address (default `127.0.0.1`, loopback only). Set `0.0.0.0` to serve the LAN/tailnet. |
| `CONFIG` | Config path (default `./config/config.json`) |
| `PUBLIC_DIR` | Frontend directory (default `./public`) |
| `HOMEDECK_TOKEN` | Optional access token. If set, requests need `Authorization: Bearer <token>`, `X-Homedeck-Token`, or the `homedeck_token` cookie; open `/?token=<token>` once in a browser to set the cookie. If unset, a warning is logged and the dashboard is open. |
| `ALLOWED_HOSTS` | Extra `Host` names, comma-separated. Defaults: `localhost`, `alpha.tail2970c8.ts.net`, `homepi.tail2970c8.ts.net`, `nvmchris.duckdns.org`; IP literals are always accepted. Other hosts get 403. |
| `DOCKER_URL` | Docker API over HTTP (e.g. a docker-socket-proxy); overrides `docker.socket` |

The server listens on loopback by default. Only bind wider (`HOST=0.0.0.0`) on a trusted network and set
`HOMEDECK_TOKEN`.

## Test

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The integration tests start the server on an ephemeral port and mock all upstreams locally.

## Configuration

See [config.example.json](config.example.json).

| Key | Meaning |
| --- | --- |
| `title` | Page title |
| `greeting` | Show "Good morning" etc. above the title |
| `services[]` | Groups: `{ "group", "items": [{ "name", "url", "icon", "description", "ping" }] }`. `icon` is an emoji or an image URL. `"ping": false` skips the status check. `"insecureTls": true` accepts a self-signed certificate for that service. |
| `docker.socket` | Path to the Docker socket |
| `docker.url` | Docker API URL (socket proxy); alternative to `docker.socket` |
| `system.disks[]` | `{ "name", "path" }` mount points to show |
| `weather` | `{ "name", "latitude", "longitude", "unit": "celsius" \| "fahrenheit" }` |
| `calendars[]` | `{ "name", "url", "color" }` ICS feed URLs |
| `calendarDays` / `calendarLimit` | How far ahead to look and how many events to show |

## Deploy on homepi (systemd)

Build on Alpha, not on the Pi (Raspberry Pi 4, arm64; needs `cargo-zigbuild` and the target):

```bash
rustup target add aarch64-unknown-linux-gnu
cargo zigbuild --release --target aarch64-unknown-linux-gnu
# binary: target/aarch64-unknown-linux-gnu/release/homedeck
```

On the Pi (once; needs `ca-certificates` for HTTPS checks):

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin homedeck
sudo install -d -o root -g root /opt/homedeck
sudo install -d -o homedeck -g homedeck -m 700 /opt/homedeck/config
```

Copy the binary, the frontend and the unit from Alpha:

```bash
scp target/aarch64-unknown-linux-gnu/release/homedeck homepi:/tmp/homedeck
scp -r public deploy/homedeck.service homepi:/tmp/
ssh homepi 'sudo install -m 755 /tmp/homedeck /opt/homedeck/homedeck &&
  sudo rm -rf /opt/homedeck/public && sudo cp -r /tmp/public /opt/homedeck/public &&
  sudo install -m 644 /tmp/homedeck.service /etc/systemd/system/homedeck.service &&
  sudo systemctl daemon-reload'
# your config (or let the first start create it from the example):
scp config/config.json homepi:/tmp/config.json
ssh homepi 'sudo install -o homedeck -g homedeck -m 600 /tmp/config.json /opt/homedeck/config/config.json'
```

Settings go into `/etc/default/homedeck` (optional, mode 600, e.g. `HOMEDECK_TOKEN=...`, `PORT=8100`,
`DOCKER_URL=http://127.0.0.1:2375`). The unit binds `0.0.0.0:3000` so the dashboard is reachable over
the tailnet: set a token. Then:

```bash
sudo systemctl enable --now homedeck
systemctl status homedeck       # memory use is shown here
```

The unit (`deploy/homedeck.service`) runs as the unprivileged `homedeck` user with a read-only system,
private `/tmp`, no new privileges, a syscall filter and a 64 MB memory cap (`MemoryMax` is only enforced
where cgroups allow it; `LimitAS` always applies). Only `/opt/homedeck/config` is writable.
To use the Docker socket directly, add `SupplementaryGroups=docker` via a drop-in; that is root-equivalent,
so prefer a read-only [docker-socket-proxy](https://github.com/Tecnativa/docker-socket-proxy) and `DOCKER_URL`.

## Health and metrics

- `GET /healthz` returns `{"status":"ok"}`. It needs no token (for probes) but the `Host` allow-list still applies.
- `GET /metrics` serves Prometheus text format. It is protected by `HOMEDECK_TOKEN` when set (send `Authorization: Bearer <token>`). Service up/latency come from the latest status checks (made when the dashboard loads); `/metrics` never triggers checks.

```yaml
scrape_configs:
  - job_name: homedeck
    authorization:
      credentials: <HOMEDECK_TOKEN>
    static_configs:
      - targets: ["localhost:3000"]
```

## Notes

- TLS certificates are verified. For self-signed targets set `"insecureTls": true` on that service or calendar (a warning is logged). Status checks count any HTTP answer below 500 as "up".
- Only `http://` and `https://` URLs are fetched. Status checks never follow redirects; calendar feeds follow at most one. Responses are capped at 5 MB.
- Weather is cached for 10 minutes, calendars for 15, status checks for 30 seconds.
- Recurring events support `FREQ` (daily/weekly/monthly/yearly), `INTERVAL`, `COUNT`, `UNTIL`, `WKST`,
  `BYDAY`, `EXDATE`, moved/cancelled instances and `TZID` (needs the system `zoneinfo`). What is not
  supported (e.g. `BYMONTHDAY`, `BYSETPOS`) is listed at the top of `src/calendar.rs`.
- Disk usage reads `statvfs` of each `system.disks[].path`.

Owner: nvmchris
