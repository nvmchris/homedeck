//! homedeck: a small self-hosted homelab dashboard server.

mod api;
mod calendar;
mod metrics;
mod net;
mod system;

use axum::{
    body::Body,
    extract::{Request, State as AxState},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    Router,
};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

const EXAMPLE_CONFIG: &str = include_str!("../config.example.json");
const COOKIE: &str = "homedeck_token";
const DEFAULT_HOSTS: [&str; 4] = [
    "localhost",
    "alpha.tail2970c8.ts.net",
    "homepi.tail2970c8.ts.net",
    "nvmchris.duckdns.org",
];
const API_PATHS: [&str; 6] = [
    "/api/config",
    "/api/system",
    "/api/docker",
    "/api/services",
    "/api/weather",
    "/api/calendar",
];
const WEATHER_URL: &str = "https://api.open-meteo.com/v1/forecast";
// Same characters JavaScript's encodeURIComponent leaves alone.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');
// The page only loads its own script/styles; icons may be images from anywhere (http/https).
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src * data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub struct State {
    pub token: Option<String>,
    /// Lower-case host names accepted in the `Host` header (IP literals always are).
    pub allowed_hosts: HashSet<String>,
    pub docker_url: Option<String>,
    pub config_path: PathBuf,
    pub public_dir: PathBuf,
    pub weather_url: String,
    net: net::Net,
    cpu: Mutex<Option<(u64, u64)>>,
    metrics: metrics::Metrics,
}

impl State {
    pub fn new(config_path: PathBuf, public_dir: PathBuf) -> State {
        State {
            token: None,
            allowed_hosts: DEFAULT_HOSTS.iter().map(|h| h.to_string()).collect(),
            docker_url: None,
            config_path,
            public_dir,
            weather_url: WEATHER_URL.into(),
            net: net::Net::new(),
            cpu: Mutex::new(None),
            metrics: metrics::Metrics::default(),
        }
    }

    /// CONFIG, PUBLIC_DIR, HOMEDECK_TOKEN, ALLOWED_HOSTS and DOCKER_URL.
    pub fn from_env() -> State {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let mut s = State::new(
            var("CONFIG").map_or_else(|| "config/config.json".into(), PathBuf::from),
            var("PUBLIC_DIR").map_or_else(|| "public".into(), PathBuf::from),
        );
        s.token = var("HOMEDECK_TOKEN");
        s.docker_url = var("DOCKER_URL");
        s.allowed_hosts.extend(
            var("ALLOWED_HOSTS")
                .unwrap_or_default()
                .split(',')
                .map(|h| h.trim().to_lowercase())
                .filter(|h| !h.is_empty()),
        );
        s
    }

    /// Read on every request so edits apply without a restart.
    fn load_config(&self) -> Result<Value, String> {
        if !self.config_path.exists() {
            if let Some(dir) = self.config_path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&self.config_path, EXAMPLE_CONFIG).map_err(|e| e.to_string())?;
            println!(
                "No config found, created {} from the example",
                self.config_path.display()
            );
        }
        let text = std::fs::read_to_string(&self.config_path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| format!("invalid config: {e}"))
    }
}

pub fn app(state: Arc<State>) -> Router {
    Router::new().fallback(handle).with_state(state)
}

async fn handle(AxState(state): AxState<Arc<State>>, req: Request) -> Response {
    // Every response, including host/auth rejections, is counted.
    let start = std::time::Instant::now();
    let path = req.uri().path().to_owned();
    let method = req.method().as_str().to_owned();
    let mut res = route(state.clone(), req).await;
    let status = res.status().as_u16();
    let route = metrics::route_label(&path, status, &API_PATHS);
    state
        .metrics
        .observe_request(route, &method, status, start.elapsed().as_secs_f64());
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

fn reply(status: StatusCode, body: impl Into<Body>, content_type: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(body.into())
        .unwrap()
}

fn text(status: StatusCode, msg: &'static str) -> Response {
    reply(status, msg, "text/plain; charset=utf-8")
}

fn json_reply(status: StatusCode, v: &Value) -> Response {
    reply(status, v.to_string(), "application/json; charset=utf-8")
}

/// Host allow-list (blocks DNS rebinding). IP literals are always allowed: a
/// rebinding attack needs a hostname.
fn host_allowed(state: &State, host: Option<&HeaderValue>) -> bool {
    let Some(host) = host.and_then(|h| h.to_str().ok()).map(str::trim) else {
        return false;
    };
    let name = if let Some(rest) = host.strip_prefix('[') {
        // [v6] or [v6]:port
        let Some((addr, tail)) = rest.split_once(']') else {
            return false;
        };
        let port_ok = tail.is_empty() || tail.strip_prefix(':').is_some_and(is_port);
        return port_ok && addr.parse::<std::net::Ipv6Addr>().is_ok();
    } else {
        match host.split_once(':') {
            Some((n, port)) if is_port(port) => n,
            Some(_) => return false,
            None => host,
        }
    };
    let name = name.to_lowercase();
    name.parse::<std::net::Ipv4Addr>().is_ok() || state.allowed_hosts.contains(&name)
}

fn is_port(p: &str) -> bool {
    !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
}

/// Constant-time comparison (length differences are folded in, not early-returned).
fn tokens_match(given: &str, token: &str) -> bool {
    let (a, b) = (given.as_bytes(), token.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

/// First source wins: Bearer header, X-Homedeck-Token, cookie, then ?token=.
fn request_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(a) = get("authorization") {
        if a.len() > 7 && a[..7].eq_ignore_ascii_case("bearer ") {
            return Some(a[7..].to_owned());
        }
    }
    if let Some(t) = get("x-homedeck-token").filter(|t| !t.is_empty()) {
        return Some(t.to_owned());
    }
    let cookie = get("cookie").and_then(|c| {
        c.split(';')
            .map(str::trim)
            .find_map(|c| c.strip_prefix(&format!("{COOKIE}=")))
            .map(|v| percent_decode_str(v).decode_utf8_lossy().into_owned())
    });
    cookie.or_else(|| query.map(str::to_owned))
}

async fn route(state: Arc<State>, req: Request) -> Response {
    if !host_allowed(&state, req.headers().get(header::HOST)) {
        return text(StatusCode::FORBIDDEN, "Forbidden host");
    }
    let path = req.uri().path().to_owned();
    // "//x" parses as a network-path reference, never a valid request here (and would
    // become an open redirect after the token login redirect).
    if path.starts_with("//") {
        return text(StatusCode::BAD_REQUEST, "Bad request");
    }
    // Liveness probe: before auth (probes carry no token) but after the Host check.
    if path == "/healthz" {
        return json_reply(StatusCode::OK, &json!({ "status": "ok" }));
    }
    if let Some(token) = &state.token {
        let query: HashMap<String, String> =
            serde_urlencoded::from_str(req.uri().query().unwrap_or("")).unwrap_or_default();
        let query_token = query.get("token").filter(|t| !t.is_empty());
        let given = request_token(req.headers(), query_token.map(String::as_str));
        if !given.is_some_and(|g| tokens_match(&g, token)) {
            return text(StatusCode::UNAUTHORIZED, "Unauthorized");
        }
        if let Some(q) = query_token.filter(|q| tokens_match(q, token)) {
            // Browser login: /?token=... sets a cookie, then drops the token from the URL.
            let cookie = format!(
                "{COOKIE}={}; HttpOnly; SameSite=Lax; Max-Age=31536000; Path=/",
                utf8_percent_encode(q, URI_COMPONENT)
            );
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, path)
                .header(header::SET_COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
        }
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    if path == "/metrics" {
        let body = state.metrics.render();
        return reply(StatusCode::OK, body, "text/plain; version=0.0.4");
    }
    if let Some(res) = api_route(&state, &path).await {
        return res;
    }
    serve_static(&state.public_dir, &path).await
}

async fn api_route(state: &Arc<State>, path: &str) -> Option<Response> {
    if !API_PATHS.contains(&path) {
        return None;
    }
    let result = match state.load_config() {
        Ok(c) => match path {
            "/api/config" => Ok(api::config(&c)),
            "/api/system" => Ok(api::system(state, &c).await),
            "/api/docker" => api::docker(state, &c)
                .await
                .inspect_err(|_| state.metrics.upstream_error("docker")),
            "/api/services" => Ok(api::services(state, &c).await),
            "/api/weather" => api::weather(state, &c)
                .await
                .inspect_err(|_| state.metrics.upstream_error("weather")),
            _ => Ok(api::calendar(state, &c).await),
        },
        Err(e) => Err(e),
    };
    Some(match result {
        Ok(v) => json_reply(StatusCode::OK, &v),
        Err(e) => json_reply(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    })
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// Serve a file from `public_dir`. The URL path is used as-is (no percent-decoding);
/// only plain names are accepted, and the resolved file must stay inside the directory
/// (a symlink pointing out is refused).
async fn serve_static(public_dir: &Path, url_path: &str) -> Response {
    let not_found = || text(StatusCode::NOT_FOUND, "Not found");
    let rel = if url_path == "/" {
        "index.html"
    } else {
        &url_path[1..]
    };
    let rel = Path::new(rel);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) || url_path.contains('\\') {
        return not_found();
    }
    let Ok(root) = tokio::fs::canonicalize(public_dir).await else {
        return not_found();
    };
    let Ok(file) = tokio::fs::canonicalize(root.join(rel)).await else {
        return not_found();
    };
    if !file.starts_with(&root) {
        return not_found();
    }
    match tokio::fs::read(&file).await {
        Ok(body) => reply(StatusCode::OK, body, content_type(&file)),
        Err(_) => not_found(),
    }
}
