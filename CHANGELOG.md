# Changelog

## [Unreleased]

### Changed
- The server is rewritten in Rust (axum + reqwest/rustls): one small binary, no Node.js needed.
  Routes, JSON shapes, config format and environment variables are unchanged.
- The server listens on `127.0.0.1` by default (was all interfaces); set `HOST=0.0.0.0` to serve the LAN.
- Docker image and compose file are replaced by a hardened systemd unit (`deploy/homedeck.service`) and
  a README section for deploying to the Pi; CI now runs `cargo fmt`, `clippy` and `test`.
- A valid `?token=` login only sets the cookie when that very token is valid.
- Added `PUBLIC_DIR` to point at the frontend directory (default `./public`).

### Added
- `GET /healthz` liveness endpoint (no token needed, Host allow-list still applies).
- `GET /metrics` Prometheus endpoint (request counts and durations, service up/latency, upstream errors, process stats, build info). Requires `HOMEDECK_TOKEN` when set.

### Fixed
- Calendar: events that started earlier stay listed under today while they still run (`DTEND`,
  `DURATION`), also recurring and moved instances.
- Calendar: recurring events respect `BYDAY`/`WKST`, `EXDATE`, moved and cancelled instances
  (`RECURRENCE-ID`, `STATUS:CANCELLED`) and `TZID` time zones. Recurring `Z` times now stay fixed in UTC,
  and events in a skipped daylight saving hour are no longer dropped.
- Opening homedeck from project-hub or after a browser restart no longer shows
  Unauthorized: the token cookie is now `SameSite=Lax` and kept for a year.

### Security
- Outbound requests (status checks, Docker, weather, calendars) only use http/https, status checks never
  follow redirects, calendar feeds follow one, and response bodies are capped at 5 MB.
- Static files: no path decoding, only plain path components, and the resolved file must stay inside
  `public/` (symlinks pointing out are refused); only GET/HEAD are served.
- Frontend: service links and icons only accept http(s) URLs (no `javascript:` URLs from the config),
  calendar colors are validated before use in styles, and upstream numbers are escaped.
- Responses carry a Content-Security-Policy, `X-Content-Type-Options`, `X-Frame-Options` and `Referrer-Policy`.
- `GET //` no longer crashes the server; malformed request URLs get 400.
- TLS certificates are verified for outbound requests; self-signed targets must opt in with `insecureTls: true` (warning logged).
- Optional `HOMEDECK_TOKEN` authentication and a `Host` allow-list (`ALLOWED_HOSTS`) against DNS rebinding.
- Docker image runs as non-root; compose uses a read-only docker-socket-proxy instead of the raw socket and no longer mounts the host root.
