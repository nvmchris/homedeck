// Hand-written Prometheus metrics (text exposition format 0.0.4). No dependencies.
const fs = require("node:fs");
const path = require("node:path");

const BUCKETS = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5];
const startTime = Date.now() / 1000;

const requests = new Map(); // "route\0method\0status" -> count
const durations = new Map(); // route -> { counts: [per bucket], sum, count }
const upstreamErrors = new Map(); // source -> count
const serviceState = new Map(); // "group\0name" -> { up, seconds }

// Label values: backslash, double quote and newline must be escaped.
const escapeLabel = (v) => String(v).replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n");
const labels = (obj) => `{${Object.entries(obj).map(([k, v]) => `${k}="${escapeLabel(v)}"`).join(",")}}`;

// Bounded route label: never the raw path (cardinality).
function routeLabel(pathname, status, apiPaths) {
  if (apiPaths.includes(pathname)) return pathname;
  if (pathname === "/healthz" || pathname === "/metrics") return pathname;
  return status === 200 ? "static" : "other";
}

function observeRequest(route, method, status, seconds) {
  const key = `${route}\0${method}\0${status}`;
  requests.set(key, (requests.get(key) || 0) + 1);
  let d = durations.get(route);
  if (!d) durations.set(route, (d = { counts: BUCKETS.map(() => 0), sum: 0, count: 0 }));
  BUCKETS.forEach((le, i) => { if (seconds <= le) d.counts[i]++; });
  d.sum += seconds;
  d.count++;
}

function upstreamError(source) {
  upstreamErrors.set(source, (upstreamErrors.get(source) || 0) + 1);
}

// Called where status checks are computed; /metrics only reports the latest result.
function recordService(group, name, up, ms) {
  serviceState.set(`${group}\0${name}`, { up, seconds: ms == null ? null : ms / 1000 });
}

function version() {
  try {
    return JSON.parse(fs.readFileSync(path.join(__dirname, "package.json"), "utf8")).version || "dev";
  } catch {}
  try {
    const m = /^## \[(\d+\.\d+\.\d+[^\]]*)\]/m.exec(fs.readFileSync(path.join(__dirname, "CHANGELOG.md"), "utf8"));
    if (m) return m[1];
  } catch {}
  return "dev";
}
const VERSION = version();

function render() {
  const out = [];
  const metric = (name, type, help, lines) => {
    out.push(`# HELP ${name} ${help}`, `# TYPE ${name} ${type}`, ...lines);
  };

  metric("homedeck_http_requests_total", "counter", "HTTP requests by route, method and status.",
    [...requests].map(([k, n]) => {
      const [route, method, status] = k.split("\0");
      return `homedeck_http_requests_total${labels({ route, method, status })} ${n}`;
    }));

  const hist = [];
  for (const [route, d] of durations) {
    BUCKETS.forEach((le, i) => hist.push(`homedeck_http_request_duration_seconds_bucket${labels({ route, le })} ${d.counts[i]}`));
    hist.push(`homedeck_http_request_duration_seconds_bucket${labels({ route, le: "+Inf" })} ${d.count}`);
    hist.push(`homedeck_http_request_duration_seconds_sum${labels({ route })} ${d.sum}`);
    hist.push(`homedeck_http_request_duration_seconds_count${labels({ route })} ${d.count}`);
  }
  metric("homedeck_http_request_duration_seconds", "histogram", "HTTP request duration by route.", hist);

  const svc = [...serviceState].map(([k, s]) => {
    const [group, name] = k.split("\0");
    return { group, name, ...s };
  });
  metric("homedeck_service_up", "gauge", "1 if the last status check succeeded, else 0.",
    svc.map((s) => `homedeck_service_up${labels({ group: s.group, name: s.name })} ${s.up ? 1 : 0}`));
  metric("homedeck_service_latency_seconds", "gauge", "Latency of the last successful status check.",
    svc.filter((s) => s.seconds != null).map((s) => `homedeck_service_latency_seconds${labels({ group: s.group, name: s.name })} ${s.seconds}`));

  metric("homedeck_upstream_errors_total", "counter", "Failed upstream fetches by source.",
    [...upstreamErrors].map(([source, n]) => `homedeck_upstream_errors_total${labels({ source })} ${n}`));

  const mem = process.memoryUsage();
  metric("process_resident_memory_bytes", "gauge", "Resident memory size in bytes.", [`process_resident_memory_bytes ${mem.rss}`]);
  metric("process_start_time_seconds", "gauge", "Process start time, unix seconds.", [`process_start_time_seconds ${startTime}`]);
  metric("nodejs_heap_used_bytes", "gauge", "V8 heap used in bytes.", [`nodejs_heap_used_bytes ${mem.heapUsed}`]);
  metric("homedeck_build_info", "gauge", "Build information.", [`homedeck_build_info${labels({ version: VERSION })} 1`]);
  return out.join("\n") + "\n";
}

module.exports = { escapeLabel, routeLabel, observeRequest, upstreamError, recordService, render };
