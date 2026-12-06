//! Lane-site lifecycle for the validator's LOCALHOST rewire (step 3, simple
//! start/probe/stop — the full TTL manager is step 4, another worker).
//!
//! The lane's site is a dev server the implementer started (detached) inside
//! the lane's folder copy, or one the harness starts here for validation.
//! Everything addresses `127.0.0.1:<lane port>` — nothing is ever served
//! publicly.
//!
//! Discovery order (`ensure_lane_site`):
//! 1. an already-registered `impl_url` that answers 2xx;
//! 2. a detached server the implementer left running on a port named in the
//!    stored `run_command` (the lane event recorded at implementer/revision
//!    completion);
//! 3. an ephemeral start: the stored `run_command` re-spawned in the lane
//!    folder with `PORT=<free loopback port>` as the hint, probed on the hint
//!    port and on the ports named in the command.
//!
//! The ephemeral server is stopped when the `LaneSite` value drops (process
//! group kill), so a validation pass never leaks a running server — the TTL
//! manager (step 4) replaces this hand-rolled stop.

use std::path::Path;
use std::time::Duration;

use store::Store;

/// Poll cadence and overall budget while waiting for a freshly spawned lane
/// server to answer.
const PROBE_INTERVAL: Duration = Duration::from_millis(300);
const PROBE_BUDGET: Duration = Duration::from_secs(15);

/// Maximum ports probed per lane site (bounded probe fan-out).
const MAX_PORT_CANDIDATES: usize = 6;

/// A live lane site: its loopback URL plus, when the harness started it, the
/// server handle that stops it on drop.
pub struct LaneSite {
    pub url: String,
    server: Option<EphemeralServer>,
}

impl LaneSite {
    /// Whether the harness started this instance (vs. finding one live).
    pub fn is_ephemeral(&self) -> bool {
        self.server.is_some()
    }
}

/// Ensure a live loopback site for the lane, best-effort (None = nothing
/// live and nothing could be started). Every outcome is logged into the
/// lane's event evidence.
pub async fn ensure_lane_site(
    store: &Store,
    run_id: &str,
    idx: i64,
    workdir: &Path,
    impl_url: Option<&str>,
) -> Option<LaneSite> {
    // 1. An already-registered URL that answers right now.
    if let Some(url) = impl_url.map(str::trim).filter(|url| !url.is_empty()) {
        if live_status(url).await.is_some() {
            let _ = store
                .append_lane_event(
                    run_id,
                    idx,
                    store::now_ms(),
                    "log",
                    &format!("validator site: lane site live at {url}"),
                )
                .await;
            return Some(LaneSite {
                url: url.to_owned(),
                server: None,
            });
        }
    }

    // 2/3. From the stored run_command (the implementer's reported serve
    // command, recorded as a lane event at phase completion).
    let command = store
        .latest_lane_event_of_kind(run_id, idx, "run_command")
        .await
        .ok()
        .flatten()
        .map(|event| event.payload)
        .unwrap_or_default();
    if command.trim().is_empty() {
        let _ = store
            .append_lane_event(
                run_id,
                idx,
                store::now_ms(),
                "log",
                "validator site: no site URL and no run_command recorded; validation proceeds on file evidence only",
            )
            .await;
        return None;
    }

    let candidates = extract_ports(&command);
    // 2. A detached server the implementer left running on a declared port.
    for port in &candidates {
        let url = loopback_url(*port);
        if live_status(&url).await.is_some() {
            let _ = store
                .append_lane_event(
                    run_id,
                    idx,
                    store::now_ms(),
                    "log",
                    &format!("validator site: implementer's detached server still live at {url}"),
                )
                .await;
            return Some(LaneSite { url, server: None });
        }
    }

    // 3. Ephemeral start: spawn the stored command in the lane folder with a
    //    free loopback port as the PORT hint, then probe hint + declared
    //    ports until one answers.
    let hint = match free_loopback_port() {
        Ok(port) => port,
        Err(e) => {
            let _ = store
                .append_lane_event(
                    run_id,
                    idx,
                    store::now_ms(),
                    "log",
                    &format!("validator site: no free loopback port for an ephemeral start ({e})"),
                )
                .await;
            return None;
        }
    };
    let server = match EphemeralServer::start(workdir, &command, hint).await {
        Ok(server) => Some(server),
        Err(e) => {
            let _ = store
                .append_lane_event(
                    run_id,
                    idx,
                    store::now_ms(),
                    "log",
                    &format!(
                        "validator site: ephemeral start failed ({})",
                        crate::util::sanitize_excerpt(&e, 200)
                    ),
                )
                .await;
            None
        }
    };
    server.as_ref()?;
    let mut probe_ports = vec![hint];
    for port in candidates {
        if port != hint && probe_ports.len() < MAX_PORT_CANDIDATES {
            probe_ports.push(port);
        }
    }
    let deadline = tokio::time::Instant::now() + PROBE_BUDGET;
    loop {
        for port in &probe_ports {
            let url = loopback_url(*port);
            if live_status(&url).await.is_some() {
                let _ = store
                    .append_lane_event(
                        run_id,
                        idx,
                        store::now_ms(),
                        "log",
                        &format!(
                            "validator site: ephemeral lane server live at {url} (stopped after validation)"
                        ),
                    )
                    .await;
                return Some(LaneSite { url, server });
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(PROBE_INTERVAL).await;
    }
    let _ = store
        .append_lane_event(
            run_id,
            idx,
            store::now_ms(),
            "log",
            "validator site: ephemeral lane server never answered; validation proceeds without a live probe",
        )
        .await;
    drop(server);
    None
}

fn loopback_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

/// HTTP status of a loopback URL, None when unreachable (loopback allowed —
/// local lanes by design).
async fn live_status(url: &str) -> Option<u16> {
    crate::net::fetch_public_status(url, true)
        .await
        .ok()
        .filter(|status| (200..300).contains(status))
}

/// Extract candidate ports from a stored run_command: bare decimal tokens in
/// the user-port range, deduped, bounded. `1024..=65535` skips flags like
/// `--bind 127.0.0.1`'s address digits and version numbers, at the cost of
/// missing privileged ports (a PoC tradeoff — the PORT hint covers those).
pub fn extract_ports(command: &str) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::new();
    let mut token = String::new();
    for ch in command.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            token.push(ch);
        } else {
            if let Ok(port) = token.parse::<u16>() {
                if (1024..=65535).contains(&port) && !out.contains(&port) {
                    out.push(port);
                    if out.len() >= MAX_PORT_CANDIDATES {
                        return out;
                    }
                }
            }
            token.clear();
        }
    }
    out
}

/// A free loopback port (bind :0, read, release).
pub fn free_loopback_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("bind 127.0.0.1:0: {e}"))?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|e| format!("local addr: {e}"))
}

/// One ephemeral lane server: `sh -c <run_command>` in the lane folder with
/// `PORT` set, in its OWN process group so the stop below can take down
/// detached (`nohup ... &`) servers the command may spawn. `kill_on_drop`
/// covers the direct child; the group kill covers the detached ones.
pub struct EphemeralServer {
    child: tokio::process::Child,
    pgid: Option<u32>,
}

impl EphemeralServer {
    pub async fn start(workdir: &Path, command: &str, port: u16) -> Result<Self, String> {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(workdir)
            .env("PORT", port.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        configure_process_group(cmd.as_std_mut());
        let child = cmd.spawn().map_err(|e| format!("lane server spawn: {e}"))?;
        // process_group(0) makes the child its own group leader, so the
        // group id IS the child's pid.
        let pgid = child.id();
        Ok(Self { child, pgid })
    }
}

#[cfg(unix)]
fn configure_process_group(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_cmd: &mut std::process::Command) {}

impl Drop for EphemeralServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if let Some(pgid) = self.pgid {
            let group = format!("-{pgid}");
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &group])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            std::thread::sleep(Duration::from_millis(150));
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &group])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    #[test]
    fn extract_ports_finds_declared_ports_in_order() {
        let ports = extract_ports("python3 -m http.server 8080 --bind 127.0.0.1");
        assert_eq!(ports, vec![8080]);
        let ports = extract_ports("vite dev on 5173 or 3000, node 22, host 127.0.0.1");
        assert_eq!(ports, vec![5173, 3000]);
        // out-of-range and privileged numbers are skipped
        assert!(extract_ports("node v22.1.0 --port 80 --host x").is_empty());
        // no number, no candidate
        assert!(extract_ports("npm run dev").is_empty());
        // bounded fan-out
        assert_eq!(
            extract_ports("8080 8081 8082 8083 8084 8085 8086 8087").len(),
            MAX_PORT_CANDIDATES
        );
    }

    #[test]
    fn free_loopback_port_yields_distinct_bindable_ports() {
        let a = free_loopback_port().unwrap();
        let b = free_loopback_port().unwrap();
        assert_ne!(a, b, "sequential :0 binds give distinct ports");
    }

    /// start/stop lifecycle: an ephemeral `python3 -m http.server` with an
    /// explicitly declared port answers on that port while the handle is
    /// alive and the port is closed again after the handle drops
    /// (process-group kill). The PORT hint only serves stacks that honor the
    /// env var; a declared port in the command is the primary mechanism.
    #[tokio::test(flavor = "multi_thread")]
    async fn ephemeral_server_starts_probes_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<h1>lane site</h1>").unwrap();
        let hint = free_loopback_port().unwrap();
        let url = loopback_url(hint);
        let server = EphemeralServer::start(
            dir.path(),
            &format!("python3 -m http.server {hint} --bind 127.0.0.1"),
            hint,
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + PROBE_BUDGET;
        let mut live = false;
        while tokio::time::Instant::now() < deadline {
            if live_status(&url).await.is_some() {
                live = true;
                break;
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
        assert!(live, "ephemeral server never answered on the PORT hint");
        drop(server);
        // The group kill must free the port: a fresh probe eventually fails.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut closed = false;
        while tokio::time::Instant::now() < deadline {
            if live_status(&url).await.is_none() {
                closed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert!(closed, "ephemeral server was not stopped on drop");
    }
}
