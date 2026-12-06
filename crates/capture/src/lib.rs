//! Headless-chromium screenshot capture for the LOCAL lab.
//!
//! Wraps the system `chromium --headless` binary: given a URL (always a
//! loopback lane dev server, `http://127.0.0.1:<lane port>`), a viewport
//! size and a timeout, produce a PNG on disk. Nothing is ever fetched from
//! a public URL — this is a local-machine capture only.
//!
//! - Settle: the `--virtual-time-budget` flag lets virtual time run ahead so
//!   JS-driven pages settle before the frame is grabbed.
//! - Binary sourcing: the `SQUADRON_CHROMIUM` env override wins, then the
//!   common system paths; a plain error when no binary is found.
//! - Timeout: the chromium process is killed when it exceeds the budget.
//! - Bounded output: the PNG on disk must be non-empty, carry the PNG magic,
//!   and stay under a size cap.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Env var that overrides the chromium binary search.
pub const CHROMIUM_ENV: &str = "SQUADRON_CHROMIUM";

/// Default cap on the produced PNG (kept small: screenshots are evidence
/// blocks, not archives).
pub const DEFAULT_MAX_PNG_BYTES: u64 = 20 * 1024 * 1024;

/// PNG magic bytes every produced screenshot must start with.
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Common system chromium locations (Linux PoC).
const COMMON_CHROMIUM_PATHS: [&str; 6] = [
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/snap/bin/chromium",
    "/usr/local/bin/chromium",
];

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("no chromium binary found (set {CHROMIUM_ENV} or install chromium)")]
    BinaryNotFound,
    #[error("failed to start chromium: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("chromium timed out after {timeout_secs}s and was killed")]
    Timeout { timeout_secs: u64 },
    #[error("chromium produced no output file at {path}")]
    MissingOutput { path: PathBuf },
    #[error("screenshot at {path} is not a PNG (bad magic bytes)")]
    NotPng { path: PathBuf },
    #[error("screenshot at {path} is {size} bytes, over the {max} byte cap")]
    TooLarge { path: PathBuf, size: u64, max: u64 },
    #[error("screenshot at {path} is empty")]
    Empty { path: PathBuf },
    #[error("screenshot output at {path} is unreadable: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// One screenshot request. `url` is always a local lane dev server
/// (`http://127.0.0.1:<lane port>`); the crate never enforces that here (it
/// has no network of its own) but callers must only pass loopback URLs.
#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub url: String,
    pub output: PathBuf,
    pub width: u32,
    pub height: u32,
    /// Virtual-time budget in ms (settle window for JS-driven pages).
    pub settle_ms: u64,
    /// Hard wall-clock cap on the chromium process.
    pub timeout: Duration,
    /// Override the size cap (tests use this to stay tiny).
    pub max_size_bytes: u64,
    /// Explicit chromium binary; when `None`, `locate()` decides
    /// (env override, then common paths).
    pub binary: Option<PathBuf>,
}

impl CaptureRequest {
    pub fn new(url: impl Into<String>, output: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            output: output.into(),
            width: 1280,
            height: 800,
            settle_ms: 5000,
            timeout: Duration::from_secs(30),
            max_size_bytes: DEFAULT_MAX_PNG_BYTES,
            binary: None,
        }
    }
}

/// Find the chromium binary: explicit override first, then the
/// `SQUADRON_CHROMIUM` env var, then the common system paths, then the
/// user-space playwright cache (sprites/dev boxes without root installs).
pub fn locate(override_binary: Option<&Path>) -> Result<PathBuf, CaptureError> {
    if let Some(explicit) = override_binary {
        return Ok(explicit.to_path_buf());
    }
    if let Ok(from_env) = std::env::var(CHROMIUM_ENV) {
        if !from_env.trim().is_empty() {
            return Ok(PathBuf::from(from_env));
        }
    }
    COMMON_CHROMIUM_PATHS
        .into_iter()
        .map(PathBuf::from)
        .chain(playwright_chromium_binaries())
        .find(|path| path.is_file())
        .ok_or(CaptureError::BinaryNotFound)
}

/// Glob the user-space playwright browser cache (newest version first) —
/// installed via `npx playwright install chromium`, common where root is not
/// available (sprites).
fn playwright_chromium_binaries() -> impl Iterator<Item = PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new().into_iter();
    };
    let cache = home.join(".cache/ms-playwright");
    let Ok(entries) = std::fs::read_dir(&cache) else {
        return Vec::new().into_iter();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("chromium-"))
        })
        .collect();
    dirs.sort();
    dirs.reverse();
    dirs.into_iter()
        .map(|dir| dir.join("chrome-linux64/chrome"))
        .collect::<Vec<_>>()
        .into_iter()
}

/// Run one screenshot capture and validate the produced file.
pub fn capture(request: &CaptureRequest) -> Result<(), CaptureError> {
    let binary = locate(request.binary.as_deref())?;
    run_chromium(&binary, request)?;
    validate_output(&request.output, request.max_size_bytes)
}

fn run_chromium(binary: &Path, request: &CaptureRequest) -> Result<(), CaptureError> {
    let screenshot_arg = format!("--screenshot={}", request.output.display());
    let window_arg = format!("--window-size={},{}", request.width, request.height);
    let budget_arg = format!("--virtual-time-budget={}", request.settle_ms);
    let mut command = Command::new(binary);
    command
        .arg("--headless=new")
        .arg("--disable-gpu")
        // User-space chromium (playwright cache) has no SUID sandbox; the
        // browser only renders loopback URLs in this PoC, so the sandbox is
        // off everywhere.
        .arg("--no-sandbox")
        .arg("--hide-scrollbars")
        .arg(&screenshot_arg)
        .arg(&window_arg)
        .arg(&budget_arg)
        .arg(&request.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = spawn_with_busy_retry(&mut command)?;

    let deadline = Instant::now() + request.timeout;
    loop {
        match child.try_wait().map_err(CaptureError::Spawn)? {
            Some(_) => return Ok(()),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CaptureError::Timeout {
                    timeout_secs: request.timeout.as_secs(),
                });
            }
            None => thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// Spawn the chromium process, retrying briefly on `ETXTBSY`
/// (`ExecutableFileBusy`). Overlays/container filesystems can report the file
/// still busy right after a write; a few short retries absorb it.
const BUSY_RETRIES: usize = 5;

fn spawn_with_busy_retry(command: &mut Command) -> Result<std::process::Child, CaptureError> {
    let mut last_busy: Option<std::io::Error> = None;
    for attempt in 0..=BUSY_RETRIES {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                last_busy = Some(err);
                if attempt < BUSY_RETRIES {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Err(err) => return Err(CaptureError::Spawn(err)),
        }
    }
    Err(CaptureError::Spawn(last_busy.unwrap_or_else(|| {
        std::io::Error::other("chromium spawn failed")
    })))
}

fn validate_output(path: &Path, max_size_bytes: u64) -> Result<(), CaptureError> {
    if !path.is_file() {
        return Err(CaptureError::MissingOutput {
            path: path.to_path_buf(),
        });
    }
    let meta = std::fs::metadata(path).map_err(|source| CaptureError::Unreadable {
        path: path.to_path_buf(),
        source,
    })?;
    let size = meta.len();
    if size > max_size_bytes {
        return Err(CaptureError::TooLarge {
            path: path.to_path_buf(),
            size,
            max: max_size_bytes,
        });
    }
    if size == 0 {
        return Err(CaptureError::Empty {
            path: path.to_path_buf(),
        });
    }
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path).map_err(|source| CaptureError::Unreadable {
        path: path.to_path_buf(),
        source,
    })?;
    std::io::Read::read_exact(&mut file, &mut head).map_err(|source| CaptureError::Unreadable {
        path: path.to_path_buf(),
        source,
    })?;
    if head != PNG_MAGIC {
        return Err(CaptureError::NotPng {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #![allow(clippy::panic)]

    use super::*;
    use std::io::Write;

    /// Write a fake "chromium" shell script. `body` is the script body; the
    /// capture crate invokes it with chromium-like args.
    fn fake_chromium(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .unwrap();
        drop(file);
        make_executable(&path);
        path
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &Path) {
        panic!("fake-chromium tests require a unix host");
    }

    /// Chromium-compatible screenshot writer: copies the `--screenshot=` arg
    /// to an output path and writes the PNG magic plus filler.
    const WRITE_FAKE_PNG: &str = r#"
for arg in "$@"; do
  case "$arg" in
    --screenshot=*) out="${arg#--screenshot=}";;
  esac
done
if [ -n "$out" ]; then
  { printf '\211PNG\015\012\032\012'; head -c 64 /dev/zero; } > "$out"
fi
"#;

    fn png_request(dir: &Path, binary: &Path, max: u64) -> CaptureRequest {
        let mut request = CaptureRequest::new("http://127.0.0.1:8123/", dir.join("shot.png"));
        request.binary = Some(binary.to_path_buf());
        request.max_size_bytes = max;
        request
    }

    #[test]
    fn capture_writes_a_validated_png_and_passes_the_flags() {
        // Record the args so we can assert the settle/window flags.
        let dir = tempfile::tempdir().unwrap();
        let mut body = format!(
            "printf '%s\\n' \"$@\" > {}/args.txt\n",
            dir.path().display()
        );
        body.push_str(WRITE_FAKE_PNG);
        let binary = fake_chromium(dir.path(), "fake-chromium", &body);
        let mut request = png_request(dir.path(), &binary, u64::MAX);
        request.settle_ms = 4321;
        request.width = 640;
        request.height = 480;
        capture(&request).unwrap();
        let png = std::fs::read(dir.path().join("shot.png")).unwrap();
        assert!(png.starts_with(&PNG_MAGIC));
        let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
        assert!(args.contains("--virtual-time-budget=4321"));
        assert!(args.contains("--window-size=640,480"));
        assert!(args.contains("--headless=new"));
        assert!(args.contains("http://127.0.0.1:8123/"));
    }

    #[test]
    fn capture_times_out_and_still_terminates() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_chromium(dir.path(), "slow-chromium", "sleep 30");
        let mut request = png_request(dir.path(), &binary, u64::MAX);
        request.timeout = Duration::from_millis(150);
        match capture(&request) {
            Err(CaptureError::Timeout { timeout_secs: 0 }) => {}
            other => panic!("expected timeout error, got {other:?}"),
        }
        assert!(!dir.path().join("shot.png").exists());
    }

    #[test]
    fn capture_rejects_a_oversized_output() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_chromium(dir.path(), "big-chromium", WRITE_FAKE_PNG);
        let request = png_request(dir.path(), &binary, 8);
        match capture(&request) {
            Err(CaptureError::TooLarge {
                size: _, max: 8, ..
            }) => {}
            other => panic!("expected too-large error, got {other:?}"),
        }
    }

    #[test]
    fn capture_rejects_a_non_png_output() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_chromium(
            dir.path(),
            "text-chromium",
            "out=''; for arg in \"$@\"; do case \"$arg\" in --screenshot=*) out=\"${arg#--screenshot=}\";; esac; done; echo hello world > \"$out\"",
        );
        let request = png_request(dir.path(), &binary, u64::MAX);
        match capture(&request) {
            Err(CaptureError::NotPng { .. }) => {}
            other => panic!("expected not-png error, got {other:?}"),
        }
    }

    #[test]
    fn capture_rejects_a_missing_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_chromium(dir.path(), "lazy-chromium", "true");
        let request = png_request(dir.path(), &binary, u64::MAX);
        match capture(&request) {
            Err(CaptureError::MissingOutput { .. }) => {}
            other => panic!("expected missing-output error, got {other:?}"),
        }
    }

    #[test]
    fn locate_uses_the_explicit_override() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_chromium(dir.path(), "explicit", WRITE_FAKE_PNG);
        let found = locate(Some(&binary)).unwrap();
        assert_eq!(found, binary);
    }

    #[test]
    fn locate_without_an_override_is_ok_or_a_plain_binary_not_found() {
        // No override in this call path: on a box without chromium this is a
        // plain BinaryNotFound; with one installed the first common path
        // wins. Either way it must not be a different error kind.
        match locate(None) {
            Ok(_) => {}
            Err(CaptureError::BinaryNotFound) => {}
            Err(other) => panic!("unexpected locate error: {other:?}"),
        }
    }
}
