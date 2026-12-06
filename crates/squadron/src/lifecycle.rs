//! Lane server lifecycle (plan decision 7).
//!
//! Lane dev servers are VIEWABLE ASSETS, not part of the run: started lazily
//! (the lanes view opened, a live link clicked, or the validator's future
//! need), kept alive by a TTL refreshed by any lanes-view poll or proxy hit,
//! and culled when the TTL expires. A culled server restarts on demand, and
//! every start/restart/failure surfaces as a `server` lane event — never
//! silent.
//!
//! Port registration: the spawned process tree is scanned against
//! `/proc/net/tcp` (and tcp6) listening sockets (~50 lines, works with any
//! dev server — no agent compliance needed). The `PORT` env passed to the
//! spawn is only a HINT; the scan decides the registered port. UI links
//! route through the `/lane/{run_id}/{idx}/…` proxy path so they survive
//! restarts (the port can change between starts).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use store::{now_ms, Store};
use tokio::sync::Mutex;

/// TTL for an unattended lane server: any lanes-view poll or proxy hit
/// refreshes it; expiry = the viewer left (plan decision 7 / Defaults 3).
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);

/// How long a fresh start may take to produce a listening socket before the
/// start is declared failed (bounded — the caller awaits this).
const START_WAIT: Duration = Duration::from_secs(8);
const START_POLL: Duration = Duration::from_millis(200);

/// Stored run_command cap: the payload is agent-derived DATA; it already ran
/// inside the lane via the run_cmd tool, but a garbage-huge event must not be
/// re-executed blindly.
const MAX_RUN_COMMAND_CHARS: usize = 2000;

/// Which lane owns (or recently owned) a server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LaneKey {
    pub run_id: String,
    pub idx: i64,
}

struct LaneServer {
    child: tokio::process::Child,
    pid: u32,
    port: u16,
    last_used: Instant,
}

/// The process-wide lane-server registry.
pub struct LaneManager {
    ttl: Duration,
    servers: Mutex<HashMap<LaneKey, LaneServer>>,
}

impl LaneManager {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_TTL)
    }

    /// Test hook: a short TTL lets the cull path run in tests without
    /// waiting a minute.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            servers: Mutex::new(HashMap::new()),
        }
    }

    /// The registered port for a lane whose server is currently running.
    pub async fn status_port(&self, run_id: &str, idx: i64) -> Option<u16> {
        let servers = self.servers.lock().await;
        servers
            .get(&LaneKey {
                run_id: run_id.to_owned(),
                idx,
            })
            .map(|s| s.port)
    }

    /// TTL heartbeat only: refresh every entry of one run (the lanes-view
    /// poll doubles as the lifecycle heartbeat — plan decision 11). No-op for
    /// lanes without a running server.
    pub async fn refresh_run(&self, run_id: &str) {
        let mut servers = self.servers.lock().await;
        for (key, server) in servers.iter_mut() {
            if key.run_id == run_id && server_child_alive(server) {
                server.last_used = Instant::now();
            }
        }
    }

    /// Ensure the lane's server is running (start it if not, restart it if
    /// the process died) and refresh its TTL. Returns the registered port.
    /// The start is bounded (~8s) — the caller (proxy, lanes view) awaits it.
    pub async fn ensure_running(&self, store: &Store, key: &LaneKey) -> Option<u16> {
        let mut servers = self.servers.lock().await;
        if let Some(server) = servers.get_mut(key) {
            if server_child_alive(server) {
                server.last_used = Instant::now();
                return Some(server.port);
            }
            // The process died (crashed, killed, OOM): restart on demand and
            // surface it — never silent (plan decision 7).
            servers.remove(key);
            drop(servers);
            return self.start_server(store, key, true).await;
        }
        drop(servers);
        self.start_server(store, key, false).await
    }

    /// Lanes view opened/polling: lazily start servers for every lane of the
    /// run that plausibly has one (a folder copy AND a persisted run_command
    /// — the run_command event is appended the moment the implementer
    /// finishes, so queued/running lanes are skipped without extra queries).
    /// Each start runs in the background so the view never blocks; entries
    /// already running just get their TTL refreshed.
    pub async fn ensure_run_lazy(self: &Arc<Self>, store: &Store, run_id: &str) {
        let Ok(lanes) = store.list_lanes(run_id).await else {
            return;
        };
        let mut to_start = Vec::new();
        {
            let servers = self.servers.lock().await;
            for lane in lanes {
                let has_copy = lane
                    .local_path
                    .as_deref()
                    .map(|p| !p.trim().is_empty())
                    .unwrap_or(false);
                let built = matches!(lane.state.as_str(), "done" | "validated" | "failed");
                if !has_copy || !built {
                    continue;
                }
                let key = LaneKey {
                    run_id: run_id.to_owned(),
                    idx: lane.idx,
                };
                if !servers.contains_key(&key) {
                    to_start.push(key);
                }
            }
        }
        if !to_start.is_empty() {
            self.refresh_run(run_id).await;
        }
        for key in to_start {
            let manager = Arc::clone(self);
            let store = store.clone();
            tokio::spawn(async move {
                manager.ensure_running(&store, &key).await;
            });
        }
    }

    /// Cull every expired entry: kill the process tree, clear the lane's
    /// impl_url, log the cull as a lane event (the UI event that says the
    /// viewer left). Culling is TTL-only — no refcounting (plan decision 7).
    pub async fn cull_expired(&self, store: &Store) {
        let mut servers = self.servers.lock().await;
        let expired: Vec<LaneKey> = servers
            .iter()
            .filter(|(_, s)| s.last_used.elapsed() >= self.ttl || !server_child_alive(s))
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(mut server) = servers.remove(&key) {
                kill_tree(server.pid, &mut server.child).await;
                let _ = store.set_lane_impl_url(&key.run_id, key.idx, None).await;
                let _ = store
                    .append_lane_event(
                        &key.run_id,
                        key.idx,
                        now_ms(),
                        "server",
                        "lane server stopped (view TTL expired or the process ended; \
                         it restarts on demand)",
                    )
                    .await;
            }
        }
    }

    /// Background reaper: wakes at ttl/4 (clamped to ≥1s) and culls expired
    /// servers. Spawned once at startup.
    pub async fn spawn_cull_loop(self: &Arc<Self>, store: Store) {
        let tick = (self.ttl / 4).max(Duration::from_secs(1));
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tick);
            loop {
                interval.tick().await;
                manager.cull_expired(&store).await;
            }
        });
    }

    /// One bounded start: read the persisted run_command + the lane's folder
    /// copy, spawn it with a PORT hint, scan the process tree's listening
    /// sockets, register the port, and log the start/restart as a lane event.
    /// (Two racing ensures for the same lane can double-spawn; the registry
    /// keeps the last winner and the loser is reaped by the cull loop — an
    /// acceptable local-harness tradeoff.)
    async fn start_server(&self, store: &Store, key: &LaneKey, restarted: bool) -> Option<u16> {
        let lane = store.get_lane(&key.run_id, key.idx).await.ok().flatten()?;
        let workdir = lane
            .local_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())?;
        let command = store
            .latest_lane_event_of_kind(&key.run_id, key.idx, "run_command")
            .await
            .ok()
            .flatten()
            .map(|e| e.payload)
            .filter(|c| {
                let t = c.trim();
                !t.is_empty() && t.chars().count() <= MAX_RUN_COMMAND_CHARS
            })?;

        let mut child = spawn_lane_server(&workdir, &command)?;
        let Some(pid) = child.id().filter(|p| *p != 0) else {
            let _ = child.kill().await;
            return None;
        };

        let port = wait_for_port(&mut child, pid).await;
        let Some(port) = port else {
            let _ = child.kill().await;
            let _ = store
                .append_lane_event(
                    &key.run_id,
                    key.idx,
                    now_ms(),
                    "server",
                    "lane server failed to start (no listening socket appeared; the \
                     run_command is re-tried on the next view)",
                )
                .await;
            return None;
        };

        self.servers.lock().await.insert(
            key.clone(),
            LaneServer {
                child,
                pid,
                port,
                last_used: Instant::now(),
            },
        );
        let _ = store
            .set_lane_impl_url(
                &key.run_id,
                key.idx,
                Some(&format!("http://127.0.0.1:{port}/")),
            )
            .await;
        let note = if restarted {
            format!("lane server RESTARTED on port {port} (previous instance ended)")
        } else {
            format!("lane server started on port {port} (ttl 60s, refreshed by views)")
        };
        let _ = store
            .append_lane_event(&key.run_id, key.idx, now_ms(), "server", &note)
            .await;
        Some(port)
    }
}

impl Default for LaneManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn the lane's persisted run_command in its folder copy. `PORT` is only
/// a hint (many dev servers honor it; the /proc scan decides the real port).
fn spawn_lane_server(workdir: &std::path::Path, command: &str) -> Option<tokio::process::Child> {
    let hint = free_loopback_port();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(workdir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(port) = hint {
        cmd.env("PORT", port.to_string());
    }
    cmd.spawn().ok()
}

/// A free loopback port for the PORT hint (bound, read, released — a race is
/// harmless: the hint is advisory and the scan registers the real port).
fn free_loopback_port() -> Option<u16> {
    TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
}

/// Poll the process tree for a listening socket; None when the start window
/// closes or the child exits without listening.
async fn wait_for_port(child: &mut tokio::process::Child, pid: u32) -> Option<u16> {
    let deadline = Instant::now() + START_WAIT;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return None;
        }
        tokio::time::sleep(START_POLL).await;
        if let Some(port) = listening_ports_for_tree(pid).first().copied() {
            return Some(port);
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// True while the spawned root process still exists and is not a zombie (a
/// killed child lingers as `Z` until reaped — that is NOT a running server).
/// Cheap /proc check; avoids needing `&mut Child::try_wait` inside
/// shared-map iterations.
fn server_child_alive(server: &LaneServer) -> bool {
    match std::fs::read_to_string(format!("/proc/{}/stat", server.pid)) {
        Ok(stat) => {
            let Some((_, rest)) = stat.rsplit_once(')') else {
                return false;
            };
            // The field right after comm) is the state char; 'Z' = zombie.
            !rest.split_whitespace().next().unwrap_or("Z").eq("Z")
        }
        Err(_) => false,
    }
}

/// Kill a whole process tree: TERM the descendants + root first (so the
/// parent does not respawn children), then KILL anything left.
async fn kill_tree(root_pid: u32, child: &mut tokio::process::Child) {
    let pids = process_tree(root_pid);
    for signal in ["-TERM", "-KILL"] {
        let mut kill = tokio::process::Command::new("kill");
        kill.arg(signal).args(pids.iter().map(|p| p.to_string()));
        let _ = kill.output().await;
    }
    let _ = child.kill().await;
}

/// All listening TCP sockets from /proc/net/tcp(6): inode → port. State 0A =
/// LISTEN. This is the sole port-registration mechanism (plan Defaults 2).
fn listen_socket_inodes() -> HashMap<u64, u16> {
    let mut map = HashMap::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 {
                continue;
            }
            if fields[3] != "0A" {
                continue;
            }
            let Some(port) = fields[1]
                .rsplit(':')
                .next()
                .and_then(|p| u16::from_str_radix(p, 16).ok())
            else {
                continue;
            };
            let Ok(inode) = fields[9].parse::<u64>() else {
                continue;
            };
            if inode != 0 {
                map.insert(inode, port);
            }
        }
    }
    map
}

/// The process tree rooted at `root`: the root plus every descendant
/// (breadth-first over /proc/*/stat PPid links).
fn process_tree(root: u32) -> Vec<u32> {
    let mut parent_of: HashMap<u32, u32> = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten() {
        let Ok(name) = entry else { continue };
        let Ok(pid) = name.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(ppid) = proc_stat_ppid(pid) {
            parent_of.insert(pid, ppid);
        }
    }
    let mut tree = vec![root];
    let mut queue = VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        for (child, parent) in &parent_of {
            if *parent == pid && !tree.contains(child) {
                tree.push(*child);
                queue.push_back(*child);
            }
        }
    }
    tree
}

/// /proc/<pid>/stat PPid (field 4; comm may contain spaces, so parse after
/// the last ')').
fn proc_stat_ppid(pid: u32) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse::<u32>().ok()
}

/// Listening sockets owned by the process tree: the fds of every tree member
/// are matched against the /proc listening table (plan decision 7: "~50
/// lines; PORT env is only a hint").
pub fn listening_ports_for_tree(root_pid: u32) -> Vec<u16> {
    let listen_inodes = listen_socket_inodes();
    if listen_inodes.is_empty() {
        return Vec::new();
    }
    let mut ports: HashSet<u16> = HashSet::new();
    for pid in process_tree(root_pid) {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            let Some(inode) = target
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if let Some(port) = listen_inodes.get(&inode) {
                ports.insert(*port);
            }
        }
    }
    let mut ports: Vec<u16> = ports.into_iter().collect();
    ports.sort_unstable();
    ports
}

/// Cheap liveness probe used by tests: is anything listening on the port?
pub fn port_is_listening(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}
