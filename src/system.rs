//! Host metrics from /proc, /sys and statvfs.

use serde_json::{json, Value};
use std::{fs, path::Path, sync::Mutex, time::Duration};

/// (idle, total) jiffies from the aggregate "cpu" line of /proc/stat.
fn cpu_times() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().next()?;
    let n: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if n.len() < 4 {
        return None;
    }
    let idle = n[3] + n.get(4).copied().unwrap_or(0); // idle + iowait
    Some((idle, n.iter().take(8).sum()))
}

/// CPU usage in percent since the previous call (first call samples for 250 ms).
pub async fn cpu_usage(last: &Mutex<Option<(u64, u64)>>) -> f64 {
    let known = *last.lock().unwrap();
    let prev = match known {
        Some(p) => p,
        None => {
            let Some(first) = cpu_times() else {
                return 0.0;
            };
            tokio::time::sleep(Duration::from_millis(250)).await;
            first
        }
    };
    let Some(now) = cpu_times() else {
        return 0.0;
    };
    *last.lock().unwrap() = Some(now);
    let total = now.1.saturating_sub(prev.1);
    let idle = now.0.saturating_sub(prev.0);
    if total > 0 {
        100.0 * (1.0 - idle as f64 / total as f64)
    } else {
        0.0
    }
}

fn memory() -> Value {
    // MemAvailable is more honest than "free", which ignores reclaimable cache.
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |key: &str| -> u64 {
        info.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let total = kb("MemTotal");
    json!({ "total": total, "used": total.saturating_sub(kb("MemAvailable")) })
}

fn disks(config: &Value) -> Vec<Value> {
    let list = match config["system"]["disks"].as_array() {
        Some(l) => l.clone(),
        None => vec![json!({ "name": "Root", "path": "/" })],
    };
    list.iter()
        .map(|d| {
            let name = d["name"].clone();
            let path = d["path"].as_str().unwrap_or("");
            match rustix::fs::statvfs(Path::new(path)) {
                Ok(s) => {
                    let total = s.f_blocks * s.f_frsize;
                    json!({ "name": name, "total": total, "used": total.saturating_sub(s.f_bavail * s.f_frsize) })
                }
                Err(e) => json!({ "name": name, "error": std::io::Error::from(e).to_string() }),
            }
        })
        .collect()
}

fn load() -> [f64; 3] {
    let s = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut it = s.split_whitespace().map(|v| v.parse().unwrap_or(0.0));
    [
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
    ]
}

fn uptime() -> f64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

fn temperature() -> Value {
    // First thermal zone, if the kernel exposes one.
    fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map_or(Value::Null, |t| json!(t / 1000.0))
}

pub async fn system(config: &Value, last_cpu: &Mutex<Option<(u64, u64)>>) -> Value {
    json!({
        "cpu": cpu_usage(last_cpu).await,
        "cores": std::thread::available_parallelism().map_or(1, |n| n.get()),
        "load": load(),
        "memory": memory(),
        "disks": disks(config),
        "temperature": temperature(),
        "uptime": uptime(),
    })
}
