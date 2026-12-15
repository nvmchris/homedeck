//! Outbound HTTP (status checks, Docker, weather, ICS) and the result cache.
//!
//! Only http/https URLs are fetched, redirects are never followed automatically
//! (callers decide) and response bodies are size-capped.

use reqwest::{redirect::Policy, Client, Url};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_BODY: usize = 5 * 1024 * 1024;

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub location: Option<String>,
}

pub struct Opts<'a> {
    pub timeout: Duration,
    pub read_body: bool,
    pub insecure_tls: bool,
    pub socket: Option<&'a Path>,
}

impl Default for Opts<'_> {
    fn default() -> Self {
        Opts {
            timeout: TIMEOUT,
            read_body: true,
            insecure_tls: false,
            socket: None,
        }
    }
}

pub struct Net {
    secure: Client,
    insecure: Client,
    cache: Mutex<HashMap<String, (Instant, Value)>>,
    warned: Mutex<HashSet<String>>,
}

fn builder() -> reqwest::ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .user_agent("homedeck")
        .connect_timeout(TIMEOUT)
}

impl Net {
    pub fn new() -> Net {
        Net {
            secure: builder().build().expect("TLS setup failed"),
            insecure: builder()
                .danger_accept_invalid_certs(true)
                .build()
                .expect("TLS setup failed"),
            cache: Mutex::new(HashMap::new()),
            warned: Mutex::new(HashSet::new()),
        }
    }

    /// GET a URL. Errors are plain strings: they are shown in the dashboard.
    pub async fn get(&self, url: &str, opts: Opts<'_>) -> Result<Response, String> {
        let url = Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("unsupported URL scheme {}", url.scheme()));
        }
        if opts.insecure_tls && url.scheme() == "https" {
            let origin = url.origin().ascii_serialization();
            if self.warned.lock().unwrap().insert(origin.clone()) {
                eprintln!("WARNING: TLS verification disabled for {origin} (insecureTls). Prefer a trusted certificate.");
            }
        }
        let socket_client;
        let client = match opts.socket {
            Some(path) => {
                socket_client = builder()
                    .unix_socket(path)
                    .build()
                    .map_err(|e| e.to_string())?;
                &socket_client
            }
            None if opts.insecure_tls => &self.insecure,
            None => &self.secure,
        };
        let mut res = client
            .get(url)
            .timeout(opts.timeout)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = res.status().as_u16();
        let location = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        if opts.read_body {
            while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url().to_string())? {
                if body.len() + chunk.len() > MAX_BODY {
                    return Err("response too large".into());
                }
                body.extend_from_slice(&chunk);
            }
        }
        Ok(Response {
            status,
            body,
            location,
        })
    }

    /// Cache a successful result for `ttl`, keyed by string. Errors are not cached.
    pub async fn cached<F, Fut>(&self, key: String, ttl: Duration, f: F) -> Result<Value, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        if let Some((time, value)) = self.cache.lock().unwrap().get(&key) {
            if time.elapsed() < ttl {
                return Ok(value.clone());
            }
        }
        let value = f().await?;
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > 512 {
            // Config edits leave stale keys behind; drop anything long expired.
            cache.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(3600));
        }
        cache.insert(key, (Instant::now(), value.clone()));
        Ok(value)
    }
}

impl Default for Net {
    fn default() -> Self {
        Net::new()
    }
}
