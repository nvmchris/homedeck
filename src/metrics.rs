//! Hand-written Prometheus metrics (text exposition format 0.0.4). No dependencies.

use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const BUCKETS: [f64; 10] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0];

#[derive(Default)]
struct Histogram {
    counts: [u64; BUCKETS.len()],
    sum: f64,
    count: u64,
}

struct Service {
    up: bool,
    seconds: Option<f64>,
}

#[derive(Default)]
struct Data {
    requests: BTreeMap<(String, String, u16), u64>, // (route, method, status)
    durations: BTreeMap<String, Histogram>,         // route
    upstream_errors: BTreeMap<String, u64>,         // source
    services: BTreeMap<(String, String), Service>,  // (group, name)
}

pub struct Metrics {
    start_time: f64,
    data: Mutex<Data>,
}

impl Default for Metrics {
    fn default() -> Self {
        let start_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        Metrics {
            start_time,
            data: Mutex::default(),
        }
    }
}

/// Label values: backslash, double quote and newline must be escaped.
pub fn escape_label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn labels(pairs: &[(&str, &str)]) -> String {
    let inner: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape_label(v)))
        .collect();
    format!("{{{}}}", inner.join(","))
}

/// Bounded route label: never the raw path (cardinality).
pub fn route_label(path: &str, status: u16, api_paths: &[&str]) -> String {
    if api_paths.contains(&path) || path == "/healthz" || path == "/metrics" {
        path.to_owned()
    } else if status == 200 {
        "static".into()
    } else {
        "other".into()
    }
}

/// Resident set size from /proc (Linux only; 0 elsewhere).
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * rustix::param::page_size() as u64)
}

impl Metrics {
    fn data(&self) -> std::sync::MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn observe_request(&self, route: String, method: &str, status: u16, seconds: f64) {
        let mut d = self.data();
        *d.requests
            .entry((route.clone(), method.to_owned(), status))
            .or_default() += 1;
        let h = d.durations.entry(route).or_default();
        for (i, le) in BUCKETS.iter().enumerate() {
            if seconds <= *le {
                h.counts[i] += 1;
            }
        }
        h.sum += seconds;
        h.count += 1;
    }

    pub fn upstream_error(&self, source: &str) {
        *self
            .data()
            .upstream_errors
            .entry(source.to_owned())
            .or_default() += 1;
    }

    /// Called where status checks are computed; /metrics only reports the latest result.
    pub fn record_service(&self, group: &str, name: &str, up: bool, ms: Option<u64>) {
        self.data().services.insert(
            (group.to_owned(), name.to_owned()),
            Service {
                up,
                seconds: ms.map(|ms| ms as f64 / 1000.0),
            },
        );
    }

    pub fn render(&self) -> String {
        let d = self.data();
        let mut out = String::new();
        let mut metric = |name: &str, kind: &str, help: &str, lines: Vec<String>| {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
            for l in lines {
                let _ = writeln!(out, "{l}");
            }
        };

        metric(
            "homedeck_http_requests_total",
            "counter",
            "HTTP requests by route, method and status.",
            d.requests
                .iter()
                .map(|((route, method, status), n)| {
                    let status = status.to_string();
                    let l = labels(&[("route", route), ("method", method), ("status", &status)]);
                    format!("homedeck_http_requests_total{l} {n}")
                })
                .collect(),
        );

        let mut hist = Vec::new();
        for (route, h) in &d.durations {
            for (le, n) in BUCKETS.iter().zip(h.counts) {
                let l = labels(&[("route", route), ("le", &le.to_string())]);
                hist.push(format!(
                    "homedeck_http_request_duration_seconds_bucket{l} {n}"
                ));
            }
            let l = labels(&[("route", route), ("le", "+Inf")]);
            hist.push(format!(
                "homedeck_http_request_duration_seconds_bucket{l} {}",
                h.count
            ));
            let l = labels(&[("route", route)]);
            hist.push(format!(
                "homedeck_http_request_duration_seconds_sum{l} {}",
                h.sum
            ));
            hist.push(format!(
                "homedeck_http_request_duration_seconds_count{l} {}",
                h.count
            ));
        }
        metric(
            "homedeck_http_request_duration_seconds",
            "histogram",
            "HTTP request duration by route.",
            hist,
        );

        let svc_labels = |(g, n): &(String, String)| labels(&[("group", g), ("name", n)]);
        metric(
            "homedeck_service_up",
            "gauge",
            "1 if the last status check succeeded, else 0.",
            d.services
                .iter()
                .map(|(k, s)| format!("homedeck_service_up{} {}", svc_labels(k), u8::from(s.up)))
                .collect(),
        );
        metric(
            "homedeck_service_latency_seconds",
            "gauge",
            "Latency of the last successful status check.",
            d.services
                .iter()
                .filter_map(|(k, s)| {
                    let secs = s.seconds?;
                    Some(format!(
                        "homedeck_service_latency_seconds{} {secs}",
                        svc_labels(k)
                    ))
                })
                .collect(),
        );

        metric(
            "homedeck_upstream_errors_total",
            "counter",
            "Failed upstream fetches by source.",
            d.upstream_errors
                .iter()
                .map(|(source, n)| {
                    format!(
                        "homedeck_upstream_errors_total{} {n}",
                        labels(&[("source", source)])
                    )
                })
                .collect(),
        );

        metric(
            "process_resident_memory_bytes",
            "gauge",
            "Resident memory size in bytes.",
            vec![format!("process_resident_memory_bytes {}", rss_bytes())],
        );
        metric(
            "process_start_time_seconds",
            "gauge",
            "Process start time, unix seconds.",
            vec![format!("process_start_time_seconds {}", self.start_time)],
        );
        metric(
            "homedeck_build_info",
            "gauge",
            "Build information.",
            vec![format!(
                "homedeck_build_info{} 1",
                labels(&[("version", env!("CARGO_PKG_VERSION"))])
            )],
        );
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn label_escaping() {
        assert_eq!(super::escape_label("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }
}
