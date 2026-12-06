use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use orchestrator::PipelineConfig;
use squadron::{router, static_dir, AppState};
use store::Store;

/// Squadron Lab data root: `SQUADRON_DATA` env, default
/// `~/.local/share/squadron-lab`, holding `squadron.db` and
/// `runs/<run_id>/lanes/<n>/` folder copies.
fn data_root() -> PathBuf {
    if let Ok(dir) = std::env::var("SQUADRON_DATA") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let default = PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("squadron-lab");
        return default;
    }
    PathBuf::from("/data")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let data_dir = data_root();
    tokio::fs::create_dir_all(&data_dir).await?;
    let db_url = std::env::var("SQUADRON_DB_URL")
        .unwrap_or_else(|_| format!("sqlite:{}?mode=rwc", data_dir.join("squadron.db").display()));
    let store = Store::connect_with_migrations(&db_url).await?;
    let store_for_reaper = store.clone();

    let mut config = PipelineConfig::default();
    config.data_dir = data_dir;
    config.test_mode = std::env::var("SQUADRON_TEST_MODE").as_deref() == Ok("1");
    // Wave D: global lane-slot cap, env-overridable (default 8).
    config.max_running_slots = orchestrator::config::max_concurrent_lanes_from_env();

    let state = AppState::new(store, config)
        .with_fixtures(std::env::var("SQUADRON_FIXTURES").as_deref() == Ok("1"))
        .with_static_dir(static_dir());
    // F24: crash-safe queue pickup — runs left `queued` in the DB by a
    // restart re-enter the FIFO queue before the server accepts requests.
    state.pickup_queued_runs().await;
    // Decision 7: the lane-server cull reaper (TTL expiry → process tree
    // killed, impl_url cleared, UI event logged).
    state.lanes.clone().spawn_cull_loop(store_for_reaper).await;
    let app = router(Arc::new(state));

    // Local-first server: binds 127.0.0.1:5555 by default (PORT env
    // overrides the port; nothing is ever served publicly).
    // SQUADRON_BIND exists ONLY for the acceptance/e2e harness: it lets the
    // lab serve on a box's non-loopback interface (e.g. a test sprite's
    // public URL). Never set it for normal local use.
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(5555);
    let host: std::net::IpAddr = std::env::var("SQUADRON_BIND")
        .ok()
        .and_then(|h| h.parse().ok())
        .unwrap_or(std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST));
    let addr = SocketAddr::from((host, port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("squadron lab listening on {addr}");
    // ConnectInfo is needed by the F3 per-IP run-creation rate limit.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
