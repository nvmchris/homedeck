use std::{process::ExitCode, sync::Arc};

#[tokio::main]
async fn main() -> ExitCode {
    let host = std::env::var("HOST").ok().filter(|h| !h.is_empty());
    // Loopback unless HOST says otherwise: the dashboard shows container and system details.
    let host = host.unwrap_or_else(|| "127.0.0.1".into());
    let port = match std::env::var("PORT").ok().filter(|p| !p.is_empty()) {
        None => 3000,
        Some(p) => match p.parse::<u16>() {
            Ok(p) => p,
            Err(_) => {
                eprintln!("invalid PORT {p:?}");
                return ExitCode::FAILURE;
            }
        },
    };
    let state = Arc::new(homedeck::State::from_env());
    if state.token.is_none() {
        eprintln!("WARNING: HOMEDECK_TOKEN is not set; the dashboard is unauthenticated.");
    }
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {host}:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("homedeck running on http://{host}:{port}");
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Err(e) = axum::serve(listener, homedeck::app(state))
        .with_graceful_shutdown(shutdown)
        .await
    {
        eprintln!("server error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
