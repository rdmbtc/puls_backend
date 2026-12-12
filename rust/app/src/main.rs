mod arc;
mod arc_pari;
mod auth;
mod cache;
mod circle;
mod db;
mod express_helpers;
mod morse;
mod ops;
mod realtime;
mod research;
mod routes_agent;
mod routes_core;
mod routes_social;
mod routes_trade;
mod signal_vault;
mod state;
mod tools_api;
mod sui_faucet;
mod units;
mod walrus_memory;
mod workers;
mod x402;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::serve::ListenerExt;
use axum::{Extension, middleware};
pub use http_reqwest as reqwest;
use tower_http::compression::CompressionLayer;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = dotenvy::dotenv();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first().map(String::as_str) {
        if first == "--help" || first == "-h" || first == "help" {
            ops::print_help();
            return;
        }
        if first == "ops" {
            let code = ops::run_cli(&args[1..]).await;
            std::process::exit(code);
        }
    }

    if let Some(path) = std::env::var_os("RUST_ANYTHING_FALLBACK_LOG") {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
    }

    let app_state = state::AppState::from_env().await;
    let io_layer = realtime::init_socket_io(Arc::clone(&app_state));
    workers::spawn_background_workers(Arc::clone(&app_state));

    let app = units::router()
        .merge(routes_core::router())
        .merge(x402::router())
        .merge(routes_trade::router())
        .merge(routes_social::router())
        .merge(routes_agent::router())
        .merge(tools_api::router())
        .merge(arc_pari::router())
        .merge(realtime::router())
        .fallback(express_helpers::json_404)
        .layer(CompressionLayer::new())
        .layer(io_layer)
        .layer(middleware::from_fn(
            express_helpers::express_global_middleware,
        ))
        .layer(Extension(app_state));

    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port)))
        .await
        .expect("binding the port");
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    let serving = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());
    tokio::select! {
        served = std::future::IntoFuture::into_future(serving) => served.expect("serving"),
        () = async {
            shutdown_signal().await;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        } => {}
    }
}

/// Ctrl-C or SIGTERM: stop accepting requests and drain in-flight connections.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
