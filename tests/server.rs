//! Integration tests: the real server on an ephemeral port, upstreams mocked locally.

use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use homedeck::State;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }
}

async fn spawn(router: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

/// Raw HTTP/1.1 GET so odd paths ("//", "/../x") reach the server unchanged.
async fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str("Host: localhost\r\n");
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply {
        status,
        head: head.to_owned(),
        body: body.to_owned(),
    }
}

async fn get_(port: u16, path: &str) -> Reply {
    raw(port, "GET", path, &[]).await
}

struct Env {
    port: u16,
    mock: u16,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Env {
    fn write_config(&self, config: &Value) {
        std::fs::write(
            self.dir.join("config.json"),
            serde_json::to_vec(config).unwrap(),
        )
        .unwrap();
    }
}

fn jsonr(v: Value) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string())
}

fn mock_router() -> Router {
    const ICS: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Standup\\, daily\r\nDTSTART:20300101T090000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nSUMMARY:Later\r\nDTSTART:20300102\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    Router::new()
        .route("/up", get(|| async { "ok" }))
        .route("/auth", get(|| async { StatusCode::UNAUTHORIZED }))
        .route("/broken", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
        .route(
            "/redir",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/up")]).into_response() }),
        )
        .route("/ics", get(|| async { ICS }))
        .route(
            "/ics-redir",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/ics")]).into_response() }),
        )
        .route(
            "/containers/json",
            get(|| async {
                jsonr(json!([
                    { "Names": ["/zeta"], "Image": "img:1", "State": "exited", "Status": "Exited (0)" },
                    { "Names": ["/beta"], "Image": "img:2", "State": "running", "Status": "Up 3 hours" },
                    { "Names": ["/alpha"], "Image": "img:3", "State": "running", "Status": "Up 1 hour (healthy)" }
                ]))
            }),
        )
        .route(
            "/forecast",
            get(|| async {
                jsonr(json!({
                    "current_units": { "temperature_2m": "°C" },
                    "current": { "temperature_2m": 12.5, "weather_code": 3, "is_day": 1 },
                    "daily": {
                        "time": ["2030-01-01", "2030-01-02"],
                        "weather_code": [3, 61],
                        "temperature_2m_max": [14.0, 11.0],
                        "temperature_2m_min": [5.0, 4.0],
                        "precipitation_probability_max": [10, 80]
                    }
                }))
            }),
        )
}

static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

async fn start(configure: impl FnOnce(&mut State, u16)) -> Env {
    let dir = std::env::temp_dir().join(format!(
        "homedeck-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(dir.join("public")).unwrap();
    std::fs::write(dir.join("public/index.html"), "<h1>hi</h1>").unwrap();
    std::fs::write(dir.join("public/app.js"), "1").unwrap();
    std::fs::write(dir.join("secret.txt"), "TOP SECRET").unwrap();
    std::os::unix::fs::symlink(dir.join("secret.txt"), dir.join("public/leak.txt")).unwrap();
    let mock = spawn(mock_router()).await;
    let mut state = State::new(dir.join("config.json"), dir.join("public"));
    state.weather_url = format!("http://127.0.0.1:{mock}/forecast");
    configure(&mut state, mock);
    let port = spawn(homedeck::app(Arc::new(state))).await;
    let env = Env { port, mock, dir };
    env.write_config(&json!({}));
    env
}

#[tokio::test]
async fn double_slash_is_400_and_server_stays_up() {
    let env = start(|_, _| {}).await;
    assert_eq!(get_(env.port, "//").await.status, 400);
    assert_eq!(get_(env.port, "//evil.example.com/").await.status, 400);
    assert_eq!(get_(env.port, "/").await.status, 200);
}

#[tokio::test]
async fn host_allow_list() {
    let env = start(|s, _| {
        s.allowed_hosts.insert("deck.example.com".into());
    })
    .await;
    let status = |h: &'static str| {
        let port = env.port;
        async move { raw(port, "GET", "/", &[("Host", h)]).await.status }
    };
    assert_eq!(status("evil.example.com").await, 403);
    assert_eq!(status("homepi.tail2970c8.ts.net:3000").await, 200);
    assert_eq!(status("192.168.1.5:8100").await, 200);
    assert_eq!(status("[::1]:3000").await, 200);
    assert_eq!(status("deck.example.com").await, 200);
    assert_eq!(status("DECK.example.com:80").await, 200);
    assert_eq!(status("evil.com:notaport").await, 403);
}

#[tokio::test]
async fn token_auth_via_header_cookie_or_query() {
    let env = start(|s, _| s.token = Some("s3cret".into())).await;
    let with = |h: Vec<(&'static str, &'static str)>| {
        let port = env.port;
        async move { raw(port, "GET", "/", &h).await.status }
    };
    assert_eq!(get_(env.port, "/").await.status, 401);
    assert_eq!(with(vec![("Authorization", "Bearer wrong")]).await, 401);
    assert_eq!(with(vec![("Authorization", "Bearer s3cret")]).await, 200);
    assert_eq!(with(vec![("X-Homedeck-Token", "s3cret")]).await, 200);
    assert_eq!(with(vec![("Cookie", "homedeck_token=s3cret")]).await, 200);
    assert_eq!(get_(env.port, "/?token=wrong").await.status, 401);
    let login = get_(env.port, "/?token=s3cret").await;
    assert_eq!(login.status, 302);
    assert!(login
        .head
        .contains("set-cookie: homedeck_token=s3cret; HttpOnly; SameSite=Lax; Max-Age=31536000"));
    assert!(login.head.contains("location: /\r\n"));
    // A valid header token must not turn a wrong ?token= into a cookie.
    let r = raw(
        env.port,
        "GET",
        "/?token=junk",
        &[("Authorization", "Bearer s3cret")],
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(!r.head.contains("set-cookie"));
    // The API is protected too.
    assert_eq!(get_(env.port, "/api/config").await.status, 401);
}

#[tokio::test]
async fn static_files_and_traversal() {
    let env = start(|_, _| {}).await;
    let index = get_(env.port, "/").await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, "<h1>hi</h1>");
    assert!(index
        .head
        .contains("content-type: text/html; charset=utf-8"));
    assert!(index.head.contains("content-security-policy:"));
    assert!(index.head.contains("x-content-type-options: nosniff"));
    assert_eq!(get_(env.port, "/app.js").await.status, 200);
    for p in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/./app.js",
        "/a/../app.js",
        "/..\\secret.txt",
        "/leak.txt", // symlink out of public/
        "/missing",
        "/api",
    ] {
        let r = get_(env.port, p).await;
        assert_eq!(r.status, 404, "{p}");
        assert!(!r.body.contains("SECRET"), "{p}");
    }
    assert_eq!(raw(env.port, "POST", "/", &[]).await.status, 405);
}

#[tokio::test]
async fn config_route_and_missing_config_is_created() {
    let env = start(|_, _| {}).await;
    env.write_config(&json!({ "title": "Lab", "greeting": false }));
    assert_eq!(
        get_(env.port, "/api/config").await.json(),
        json!({ "title": "Lab", "greeting": false })
    );
    env.write_config(&json!({}));
    assert_eq!(
        get_(env.port, "/api/config").await.json(),
        json!({ "title": "homedeck", "greeting": true })
    );
    std::fs::remove_file(env.dir.join("config.json")).unwrap();
    let r = get_(env.port, "/api/config").await;
    assert_eq!(r.json()["title"], "Homelab"); // created from config.example.json
    std::fs::write(env.dir.join("config.json"), "{ nope").unwrap();
    let bad = get_(env.port, "/api/config").await;
    assert_eq!(bad.status, 502);
    assert!(bad.json()["error"]
        .as_str()
        .unwrap()
        .contains("invalid config"));
}

#[tokio::test]
async fn system_shape() {
    let env = start(|_, _| {}).await;
    env.write_config(&json!({ "system": { "disks": [
        { "name": "Root", "path": "/" }, { "name": "Gone", "path": "/nonexistent-dir" } ] } }));
    let s = get_(env.port, "/api/system").await.json();
    assert!(s["cpu"].is_number() && s["cores"].as_u64().unwrap() >= 1);
    assert_eq!(s["load"].as_array().unwrap().len(), 3);
    assert!(s["memory"]["total"].as_u64().unwrap() > 0);
    assert!(s["memory"]["used"].as_u64().unwrap() <= s["memory"]["total"].as_u64().unwrap());
    assert!(s["disks"][0]["total"].as_u64().unwrap() > 0);
    assert!(s["disks"][1]["error"].is_string());
    assert!(s["uptime"].as_f64().unwrap() > 0.0);
    assert!(s.get("temperature").is_some());
}

#[tokio::test]
async fn services_status_checks() {
    let env = start(|_, _| {}).await;
    let m = env.mock;
    env.write_config(&json!({ "services": [{ "group": "G", "items": [
        { "name": "up", "url": format!("http://127.0.0.1:{m}/up") },
        { "name": "auth", "url": format!("http://127.0.0.1:{m}/auth") },
        { "name": "broken", "url": format!("http://127.0.0.1:{m}/broken") },
        { "name": "redir", "url": format!("http://127.0.0.1:{m}/redir") },
        { "name": "noping", "url": format!("http://127.0.0.1:{m}/up"), "ping": false },
        { "name": "nourl" },
        { "name": "refused", "url": "http://127.0.0.1:1/" },
        { "name": "file", "url": "file:///etc/passwd" },
        { "name": "js", "url": "javascript:alert(1)" },
    ]}]}));
    let groups = get_(env.port, "/api/services").await.json();
    assert_eq!(groups[0]["group"], "G");
    let items = groups[0]["items"].as_array().unwrap();
    let up = |name: &str| items.iter().find(|i| i["name"] == name).unwrap()["status"].clone();
    assert_eq!(up("up")["up"], true);
    assert!(up("up")["ms"].is_number());
    assert_eq!(up("auth")["up"], true); // any answer below 500
    assert_eq!(up("broken")["up"], false);
    assert_eq!(up("redir")["up"], true); // 302 itself counts; not followed
    assert!(up("noping").is_null() && up("nourl").is_null());
    assert_eq!(up("refused"), json!({ "up": false, "ms": null }));
    // Non-http(s) schemes are never fetched.
    assert_eq!(up("file"), json!({ "up": false, "ms": null }));
    assert_eq!(up("js"), json!({ "up": false, "ms": null }));
}

#[tokio::test]
async fn docker_via_url_sorted_running_first() {
    let env = start(|s, mock| s.docker_url = Some(format!("http://127.0.0.1:{mock}"))).await;
    let list = get_(env.port, "/api/docker").await.json();
    let names: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta", "zeta"]);
    assert_eq!(list[0]["status"], "Up 1 hour (healthy)");
    assert_eq!(list[2]["state"], "exited");
}

#[tokio::test]
async fn docker_error_is_502() {
    let env = start(|s, _| s.docker_url = Some("http://127.0.0.1:1".into())).await;
    let r = get_(env.port, "/api/docker").await;
    assert_eq!(r.status, 502);
    assert!(r.json()["error"].is_string());
}

#[tokio::test]
async fn weather_shape_and_disabled() {
    let env = start(|_, _| {}).await;
    assert_eq!(get_(env.port, "/api/weather").await.body, "null");
    env.write_config(
        &json!({ "weather": { "name": "Vienna", "latitude": 48.21, "longitude": 16.37 } }),
    );
    let w = get_(env.port, "/api/weather").await.json();
    assert_eq!(w["name"], "Vienna");
    assert_eq!(w["unit"], "°C");
    assert_eq!(w["current"]["weather_code"], 3);
    assert_eq!(
        w["daily"][1],
        json!({ "date": "2030-01-02", "code": 61, "max": 11.0, "min": 4.0, "rain": 80 })
    );
}

#[tokio::test]
async fn calendar_events_redirect_and_limits() {
    let env = start(|_, _| {}).await;
    let m = env.mock;
    env.write_config(&json!({
        "calendarDays": 36500, "calendarLimit": 5,
        "calendars": [
            { "name": "Direct", "url": format!("http://127.0.0.1:{m}/ics"), "color": "#f59e0b" },
            { "name": "Redirected", "url": format!("http://127.0.0.1:{m}/ics-redir") },
            { "name": "Broken", "url": format!("http://127.0.0.1:{m}/broken") },
            { "name": "File", "url": "file:///etc/passwd" },
        ]
    }));
    let ev = get_(env.port, "/api/calendar").await.json();
    let ev = ev.as_array().unwrap();
    assert_eq!(ev.len(), 4); // 2 events from each of the 2 working feeds
    assert_eq!(ev[0]["title"], "Standup, daily");
    assert_eq!(ev[0]["start"], "2030-01-01T09:00:00.000Z");
    assert_eq!(ev[0]["allDay"], false);
    assert_eq!(ev[0]["calendar"], "Direct");
    assert_eq!(ev[0]["color"], "#f59e0b");
    assert!(ev
        .iter()
        .any(|e| e["title"] == "Later" && e["allDay"] == true));
    // Events are sorted by start.
    let starts: Vec<_> = ev.iter().map(|e| e["start"].as_str().unwrap()).collect();
    assert!(starts.windows(2).all(|w| w[0] <= w[1]));
}

#[tokio::test]
async fn healthz_needs_no_token_but_checks_host() {
    let env = start(|s, _| s.token = Some("s3cret".into())).await;
    let ok = get_(env.port, "/healthz").await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.json(), json!({ "status": "ok" }));
    let bad = raw(env.port, "GET", "/healthz", &[("Host", "evil.example.com")]).await;
    assert_eq!(bad.status, 403);
}

#[tokio::test]
async fn metrics_need_token_and_use_bounded_routes() {
    let env = start(|s, _| s.token = Some("s3cret".into())).await;
    let auth = [("Authorization", "Bearer s3cret")];
    assert_eq!(get_(env.port, "/metrics").await.status, 401);
    raw(env.port, "GET", "/random-path-12345", &auth).await;
    let r = raw(env.port, "GET", "/metrics", &auth).await;
    assert_eq!(r.status, 200);
    assert!(r.head.contains("content-type: text/plain; version=0.0.4"));
    assert!(r
        .body
        .contains(r#"homedeck_http_requests_total{route="other",method="GET",status="404"} 1"#));
    assert!(r
        .body
        .contains(r#"homedeck_http_request_duration_seconds_bucket{route="other",le="+Inf"}"#));
    assert!(r.body.contains(r#"homedeck_build_info{version=""#));
    assert!(!r.body.contains("random-path-12345"));
}

#[tokio::test]
async fn metrics_record_service_status() {
    let env = start(|_, _| {}).await;
    let m = env.mock;
    env.write_config(&json!({ "services": [{ "group": "G", "items": [
        { "name": "up", "url": format!("http://127.0.0.1:{m}/up") },
        { "name": "broken", "url": format!("http://127.0.0.1:{m}/broken") },
    ]}]}));
    get_(env.port, "/api/services").await;
    let body = get_(env.port, "/metrics").await.body;
    assert!(body.contains(r#"homedeck_service_up{group="G",name="up"} 1"#));
    assert!(body.contains(r#"homedeck_service_up{group="G",name="broken"} 0"#));
    assert!(body.contains(r#"homedeck_service_latency_seconds{group="G",name="up"}"#));
}
