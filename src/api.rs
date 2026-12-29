//! The JSON widgets behind /api/*.

use crate::{
    calendar::{occurrences, parse_ics, FEED_BUDGET},
    net::Opts,
    system, State,
};
use chrono::{DateTime, Duration as Days, Local, Utc};
use reqwest::Url;
use serde_json::{json, Map, Value};
use std::{path::Path, time::Duration};

const PING_TIMEOUT: Duration = Duration::from_secs(5);

pub fn config(c: &Value) -> Value {
    json!({
        "title": c["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("homedeck"),
        "greeting": c["greeting"] != json!(false),
    })
}

pub async fn system(state: &State, c: &Value) -> Value {
    system::system(c, &state.cpu).await
}

// DOCKER_URL (env) or docker.url (config) point at a docker-socket-proxy over HTTP;
// otherwise the Unix socket is used.
pub async fn docker(state: &State, c: &Value) -> Result<Value, String> {
    let base = state
        .docker_url
        .as_deref()
        .or_else(|| c["docker"]["url"].as_str());
    let res = match base {
        Some(base) => {
            let url = Url::parse(base)
                .and_then(|b| b.join("/containers/json?all=true"))
                .map_err(|e| format!("invalid Docker URL: {e}"))?;
            state.net.get(url.as_str(), Opts::default()).await?
        }
        None => {
            let socket = c["docker"]["socket"]
                .as_str()
                .unwrap_or("/var/run/docker.sock");
            let opts = Opts {
                socket: Some(Path::new(socket)),
                ..Opts::default()
            };
            state
                .net
                .get("http://localhost/containers/json?all=true", opts)
                .await?
        }
    };
    if res.status != 200 {
        return Err(format!("Docker API returned {}", res.status));
    }
    let list: Vec<Value> = serde_json::from_slice(&res.body).map_err(|e| e.to_string())?;
    let mut out: Vec<Value> = list
        .iter()
        .map(|c| {
            let name = c["Names"][0].as_str().unwrap_or("");
            json!({
                "name": name.strip_prefix('/').unwrap_or(name),
                "image": c["Image"],
                "state": c["State"], // running, exited, paused, restarting, ...
                "status": c["Status"], // e.g. "Up 3 hours (healthy)"
            })
        })
        .collect();
    out.sort_by_key(|c| {
        (
            c["state"] != json!("running"),
            c["name"].as_str().unwrap_or("").to_lowercase(),
        )
    });
    Ok(Value::Array(out))
}

async fn ping(state: &State, url: &str, insecure_tls: bool) -> Value {
    let start = std::time::Instant::now();
    let opts = Opts {
        timeout: PING_TIMEOUT,
        read_body: false,
        insecure_tls,
        socket: None,
    };
    match state.net.get(url, opts).await {
        // Any HTTP answer (even 401/403) means the service is up.
        Ok(res) => json!({ "up": res.status < 500, "ms": start.elapsed().as_millis() as u64 }),
        Err(_) => json!({ "up": false, "ms": null }),
    }
}

pub async fn services(state: &std::sync::Arc<State>, c: &Value) -> Value {
    let mut groups = Vec::new();
    for group in c["services"].as_array().into_iter().flatten() {
        let mut tasks = Vec::new();
        for item in group["items"].as_array().into_iter().flatten() {
            let state = state.clone();
            let item = item.clone();
            let group_name = group["group"].as_str().unwrap_or("").to_owned();
            tasks.push(tokio::spawn(async move {
                let mut item = item;
                let status = match item["url"].as_str().filter(|u| !u.is_empty()) {
                    Some(url) if item["ping"] != json!(false) => {
                        let insecure = item["insecureTls"] == json!(true);
                        let url = url.to_owned();
                        let s = state.clone();
                        state
                            .net
                            .cached(
                                format!("ping:{url}"),
                                Duration::from_secs(30),
                                || async move { Ok(ping(&s, &url, insecure).await) },
                            )
                            .await
                            .unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                // Mirror the latest (possibly cached) result; /metrics itself never pings.
                if let Some(up) = status["up"].as_bool() {
                    let name = item["name"].as_str().or(item["url"].as_str()).unwrap_or("");
                    state
                        .metrics
                        .record_service(&group_name, name, up, status["ms"].as_u64());
                }
                if let Some(o) = item.as_object_mut() {
                    o.insert("status".into(), status);
                }
                item
            }));
        }
        let mut items = Vec::new();
        for t in tasks {
            items.push(t.await.unwrap_or(Value::Null));
        }
        let mut g: Map<String, Value> = group.as_object().cloned().unwrap_or_default();
        g.insert("items".into(), Value::Array(items));
        groups.push(Value::Object(g));
    }
    Value::Array(groups)
}

fn param(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

// Open-Meteo, no API key.
pub async fn weather(state: &State, c: &Value) -> Result<Value, String> {
    let w = &c["weather"];
    if w.is_null() || w == &json!(false) {
        return Ok(Value::Null);
    }
    let params = serde_urlencoded::to_string([
        ("latitude", param(&w["latitude"])),
        ("longitude", param(&w["longitude"])),
        ("current", "temperature_2m,apparent_temperature,relative_humidity_2m,wind_speed_10m,weather_code,is_day".into()),
        ("daily", "weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max".into()),
        ("timezone", "auto".into()),
        ("forecast_days", "5".into()),
        ("temperature_unit", if w["unit"] == json!("fahrenheit") { "fahrenheit" } else { "celsius" }.into()),
    ])
    .map_err(|e| e.to_string())?;
    let name = w["name"].clone();
    let url = format!("{}?{params}", state.weather_url);
    state
        .net
        .cached(
            format!("weather:{params}"),
            Duration::from_secs(600),
            || async {
                let res = state.net.get(&url, Opts::default()).await?;
                if res.status != 200 {
                    return Err(format!("Open-Meteo returned {}", res.status));
                }
                let data: Value = serde_json::from_slice(&res.body).map_err(|e| e.to_string())?;
                let times = data["daily"]["time"]
                    .as_array()
                    .ok_or("unexpected Open-Meteo response")?;
                let daily: Vec<Value> = times
                    .iter()
                    .enumerate()
                    .map(|(i, date)| {
                        json!({
                            "date": date,
                            "code": data["daily"]["weather_code"][i],
                            "max": data["daily"]["temperature_2m_max"][i],
                            "min": data["daily"]["temperature_2m_min"][i],
                            "rain": data["daily"]["precipitation_probability_max"][i],
                        })
                    })
                    .collect();
                Ok(json!({
                    "name": name,
                    "unit": data["current_units"]["temperature_2m"],
                    "current": data["current"],
                    "daily": daily,
                }))
            },
        )
        .await
}

async fn fetch_ics(state: &State, url: &str, insecure_tls: bool) -> Result<Value, String> {
    let opts = || Opts {
        insecure_tls,
        ..Opts::default()
    };
    let mut res = state.net.get(url, opts()).await?;
    // Follow at most one redirect (http/https only: Net::get rejects other schemes).
    if (300..400).contains(&res.status) {
        if let Some(loc) = &res.location {
            let next = Url::parse(url)
                .and_then(|b| b.join(loc))
                .map_err(|e| e.to_string())?;
            res = state.net.get(next.as_str(), opts()).await?;
        }
    }
    if res.status != 200 {
        return Err(format!("HTTP {}", res.status));
    }
    Ok(Value::String(
        String::from_utf8_lossy(&res.body).into_owned(),
    ))
}

fn iso(d: DateTime<Utc>) -> String {
    d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub async fn calendar(state: &std::sync::Arc<State>, c: &Value) -> Value {
    let days = c["calendarDays"].as_i64().filter(|&d| d > 0).unwrap_or(14);
    let limit = c["calendarLimit"].as_u64().filter(|&d| d > 0).unwrap_or(12) as usize;
    let from = Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|d| d.and_local_timezone(Local).earliest())
        .map_or_else(Utc::now, |d| d.with_timezone(&Utc));
    let to = from + Days::days(days);

    let tasks: Vec<_> = c["calendars"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|feed| {
            let state = state.clone();
            let feed = feed.clone();
            tokio::spawn(async move {
                let url = feed["url"].as_str().unwrap_or("").to_owned();
                let insecure = feed["insecureTls"] == json!(true);
                let s = state.clone();
                let u = url.clone();
                let text = state
                    .net
                    .cached(
                        format!("ics:{url}"),
                        Duration::from_secs(900),
                        || async move { fetch_ics(&s, &u, insecure).await },
                    )
                    .await;
                match text {
                    Ok(text) => {
                        let events = parse_ics(text.as_str().unwrap_or(""));
                        let mut budget = FEED_BUDGET;
                        let mut found: Vec<_> = events
                            .iter()
                            .flat_map(|ev| {
                                // Only the first `limit` of each event can make the cut.
                                occurrences(ev, from, to, &mut budget)
                                    .into_iter()
                                    .take(limit)
                                    .map(move |start| (start, ev))
                            })
                            .collect();
                        found.sort_by_key(|(start, _)| *start);
                        found
                            .into_iter()
                            .take(limit)
                            .map(|(start, ev)| {
                                let title = ev.title.as_deref().unwrap_or("(no title)");
                                let mut e = Map::new();
                                e.insert("title".into(), json!(title));
                                e.insert("start".into(), json!(iso(start)));
                                e.insert("allDay".into(), json!(ev.all_day));
                                e.insert("calendar".into(), feed["name"].clone());
                                e.insert("color".into(), feed["color"].clone());
                                (start, e)
                            })
                            .collect()
                    }
                    Err(err) => {
                        state.metrics.upstream_error("calendar");
                        eprintln!(
                            "Calendar \"{}\": {err}",
                            feed["name"].as_str().unwrap_or("")
                        );
                        Vec::new()
                    }
                }
            })
        })
        .collect();
    let mut all: Vec<(DateTime<Utc>, Map<String, Value>)> = Vec::new();
    for t in tasks {
        all.extend(t.await.unwrap_or_default());
    }
    all.sort_by_key(|(start, _)| *start);
    Value::Array(
        all.into_iter()
            .take(limit)
            .map(|(_, mut e)| {
                e.retain(|_, v| !v.is_null());
                Value::Object(e)
            })
            .collect(),
    )
}
