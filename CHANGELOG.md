# Changelog

## [Unreleased]

### Added
- `GET /healthz` liveness endpoint (no token needed, Host allow-list still applies) and a Docker `HEALTHCHECK`.
- `GET /metrics` Prometheus endpoint (request counts and durations, service up/latency, upstream errors, process stats, build info). Requires `HOMEDECK_TOKEN` when set.

### Fixed
- Opening homedeck from project-hub or after a browser restart no longer shows
  Unauthorized: the token cookie is now `SameSite=Lax` and kept for a year.

### Security
- `GET //` no longer crashes the server; malformed request URLs get 400.
- TLS certificates are verified for outbound requests; self-signed targets must opt in with `insecureTls: true` (warning logged).
- Optional `HOMEDECK_TOKEN` authentication and a `Host` allow-list (`ALLOWED_HOSTS`) against DNS rebinding.
- Docker image runs as non-root; compose uses a read-only docker-socket-proxy instead of the raw socket and no longer mounts the host root.
