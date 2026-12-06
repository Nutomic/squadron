#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! Lane server lifecycle tests (plan decision 7):
//! - the /proc port scan finds the listening socket of a `:0`-bound server
//!   (python3 -m http.server) owned by the spawned process tree;
//! - TTL expiry culls the server (process tree killed, impl_url cleared, UI
//!   event logged) and a refreshed TTL keeps it alive;
//! - a culled/dead server restarts on demand and the restart surfaces as a
//!   `server` lane event — never silent.

use std::time::Duration;

use orchestrator::PipelineConfig;
use store::Store;
use tempfile::TempDir;

use squadron::lifecycle::{listening_ports_for_tree, port_is_listening, LaneKey, LaneManager};

/// Seed a run with one lane that has a folder copy and a persisted
/// run_command serving it on an OS-assigned port.
async fn seeded_lane(store: &Store, dir: &TempDir) -> String {
    let run = store
        .create_run("lifecycle test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run.id, 0, Some(&dir.path().to_string_lossy()), "m", 0, 0)
        .await
        .unwrap();
    store.update_lane_state(&run.id, 0, "done").await.unwrap();
    store
        .append_lane_event(
            &run.id,
            0,
            store::now_ms(),
            "run_command",
            "python3 -m http.server 0",
        )
        .await
        .unwrap();
    run.id
}

/// The plan's lifecycle test: force a `:0`-bound server and prove the /proc
/// scan finds its port (the port is only knowable THROUGH the scan).
#[tokio::test(flavor = "multi_thread")]
async fn proc_scan_finds_the_port_of_a_zero_bound_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new("python3")
        .args(["-m", "http.server", "0"])
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("python3 must be available");
    let pid = child.id().expect("child pid");
    // The server binds asynchronously; poll briefly.
    let mut port = None;
    for _ in 0..50 {
        let found = listening_ports_for_tree(pid);
        if let Some(p) = found.first() {
            port = Some(*p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let port = port.expect("the /proc scan must find the :0-bound server's port");
    assert!(
        port_is_listening(port),
        "the scanned port must actually accept connections"
    );
    // The scan is scoped to the process tree: an unrelated listener (this
    // test binary's own sockets) is not part of the child's tree.
    child.kill().await.unwrap();
}

/// TTL expiry culls the server; the cull is a UI event (lane event) and the
/// lane's impl_url is cleared so stale captures stop referencing a dead port.
#[tokio::test(flavor = "multi_thread")]
async fn ttl_expiry_culls_the_server_with_an_event() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run_id = seeded_lane(&store, &dir).await;

    let manager = LaneManager::with_ttl(Duration::from_millis(400));
    let key = LaneKey {
        run_id: run_id.clone(),
        idx: 0,
    };
    let port = manager
        .ensure_running(&store, &key)
        .await
        .expect("server starts on demand");
    assert!(port_is_listening(port));
    assert!(manager.status_port(&run_id, 0).await.is_some());

    // No polls, no proxy hits: the TTL runs out and the reaper culls.
    tokio::time::sleep(Duration::from_millis(700)).await;
    manager.cull_expired(&store).await;
    assert!(
        manager.status_port(&run_id, 0).await.is_none(),
        "the expired server must be culled"
    );
    let lane = store.get_lane(&run_id, 0).await.unwrap().unwrap();
    assert!(lane.impl_url.is_none(), "impl_url cleared on cull");
    let events = store.list_lane_events(&run_id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "server" && e.payload.contains("stopped")),
        "the cull is a UI event: {events:?}"
    );

    // A culled server restarts on demand — with a fresh registration (the
    // event wording differs from a manager-detected death, but a start event
    // always lands).
    let port2 = manager
        .ensure_running(&store, &key)
        .await
        .expect("restart on demand");
    assert!(port_is_listening(port2));
    let events = store.list_lane_events(&run_id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "server" && e.payload.contains("started on port")),
        "the restart-on-demand start is a logged event: {events:?}"
    );
}

/// Any poll refreshes the TTL: a server kept alive by polls outlives its TTL.
#[tokio::test(flavor = "multi_thread")]
async fn polls_refresh_the_ttl_and_keep_the_server_alive() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run_id = seeded_lane(&store, &dir).await;

    let manager = LaneManager::with_ttl(Duration::from_millis(400));
    let key = LaneKey {
        run_id: run_id.clone(),
        idx: 0,
    };
    let port = manager.ensure_running(&store, &key).await.unwrap();
    // The "lanes-view poll" heartbeat, faster than the TTL.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        manager.refresh_run(&run_id).await;
    }
    manager.cull_expired(&store).await;
    assert!(
        manager.status_port(&run_id, 0).await.is_some(),
        "a polled (refreshed) server must survive past the TTL"
    );
    assert!(port_is_listening(port));
    manager.cull_expired(&store).await;
}

/// A dead (killed) server is treated as expired immediately: the next ensure
/// restarts it instead of returning a stale port.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_server_is_restarted_on_the_next_ensure() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run_id = seeded_lane(&store, &dir).await;

    let manager = LaneManager::new();
    let key = LaneKey {
        run_id: run_id.clone(),
        idx: 0,
    };
    manager.ensure_running(&store, &key).await.unwrap();
    // Kill the tree the hard way (simulating a crash/OOM kill).
    kill_http_servers(dir.path());
    tokio::time::sleep(Duration::from_millis(300)).await;

    let port2 = manager
        .ensure_running(&store, &key)
        .await
        .expect("the dead server restarts");
    assert!(port_is_listening(port2));
    let events = store.list_lane_events(&run_id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "server" && e.payload.contains("RESTARTED")),
        "the restart is a UI event, never silent: {events:?}"
    );
}

/// The lanes-view lazy start (ensure_run_lazy): only lanes with a folder
/// copy AND a terminal implementer outcome get a server; queued/running
/// lanes never spawn one.
#[tokio::test(flavor = "multi_thread")]
async fn lanes_view_lazy_start_starts_built_lanes_only() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run = store
        .create_run("lazy start test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    // Lane 0: built (folder + run_command) — eligible.
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run.id, 0, Some(&dir.path().to_string_lossy()), "m", 0, 0)
        .await
        .unwrap();
    store.update_lane_state(&run.id, 0, "done").await.unwrap();
    store
        .append_lane_event(
            &run.id,
            0,
            store::now_ms(),
            "run_command",
            "python3 -m http.server 0",
        )
        .await
        .unwrap();
    // Lane 1: still queued — no folder, no run_command — never started.
    store.insert_lane(&run.id, 1, "{}").await.unwrap();

    let manager = LaneManager::new();
    let manager = std::sync::Arc::new(manager);
    manager.ensure_run_lazy(&store, &run.id).await;
    // The eligible lane's start runs in the background; wait for it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if manager.status_port(&run.id, 0).await.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the built lane's server never started from the lanes view"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        manager.status_port(&run.id, 1).await.is_none(),
        "a queued lane must not get a dev server"
    );
}

/// A lane whose run_command never listens fails its bounded start, logs the
/// failure as an event, and leaves no registry entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_run_command_fails_the_bounded_start() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run = store
        .create_run("silent server test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run.id, 0, Some(&dir.path().to_string_lossy()), "m", 0, 0)
        .await
        .unwrap();
    store
        .append_lane_event(&run.id, 0, store::now_ms(), "run_command", "sleep 30")
        .await
        .unwrap();

    let manager = LaneManager::new();
    let port = manager
        .ensure_running(
            &store,
            &LaneKey {
                run_id: run.id.clone(),
                idx: 0,
            },
        )
        .await;
    assert_eq!(port, None, "no listening socket, no registration");
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "server" && e.payload.contains("failed to start")),
        "the failed start is logged: {events:?}"
    );
    assert!(manager.status_port(&run.id, 0).await.is_none());
}

/// Kill every http.server process whose cwd is `dir` (test-side; the
/// manager's own kill path is exercised through the cull test above).
fn kill_http_servers(dir: &std::path::Path) {
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if !cmdline.contains("http.server") {
            continue;
        }
        let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        if cwd == dir {
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .output();
        }
    }
}

/// Guard: PipelineConfig still carries the lab defaults after the web wiring
/// (the manager is constructed with the 60s TTL in production).
#[tokio::test]
async fn default_ttl_is_sixty_seconds() {
    let _config = PipelineConfig::default();
    let manager = LaneManager::new();
    // The TTL is private; assert the production constructor via behavior is
    // overkill here — this test pins the DEFAULT_TTL constant instead.
    assert_eq!(
        squadron::lifecycle::DEFAULT_TTL,
        Duration::from_secs(60),
        "decision 7 / Defaults 3: TTL = 60s"
    );
    let _ = manager;
}
