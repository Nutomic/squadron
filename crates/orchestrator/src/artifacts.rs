use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::write::GzEncoder;
use flate2::Compression;

use crate::config::PipelineConfig;

pub fn lane_artifacts_dir(cfg: &PipelineConfig, run_id: &str, lane_idx: i64) -> PathBuf {
    cfg.data_dir
        .join("runs")
        .join(run_id)
        .join(format!("lane-{lane_idx}"))
}

pub async fn ensure_dir(path: &Path) -> std::io::Result<()> {
    tokio::fs::create_dir_all(path).await
}

pub async fn collect_artifacts(
    cfg: &PipelineConfig,
    run_id: &str,
    lane_idx: i64,
    workdir: &Path,
    console_tail: &str,
) -> Result<(String, String, Option<i64>, Option<i64>), String> {
    let dir = lane_artifacts_dir(cfg, run_id, lane_idx);
    ensure_dir(&dir).await.map_err(|e| e.to_string())?;

    let tarball_path = dir.join("source.tar.gz");
    create_tarball(workdir, &tarball_path).map_err(|e| format!("tarball: {e}"))?;

    let (tokei_json, files_count, loc_count) = run_tokei(workdir).unwrap_or_else(|_| {
        // fallback: count files roughly
        let (f, l) = rough_counts(workdir);
        (
            serde_json::json!({"files": f, "loc": l}).to_string(),
            Some(f),
            Some(l),
        )
    });

    // persist console tail (truncated ~4KB) alongside
    let tail_path = dir.join("console_tail.txt");
    let tail_trunc: String = console_tail
        .chars()
        .rev()
        .take(4096)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let _ = tokio::fs::write(&tail_path, &tail_trunc).await;

    Ok((
        tarball_path.to_string_lossy().to_string(),
        tokei_json,
        files_count,
        loc_count,
    ))
}

fn create_tarball(src_dir: &Path, dest: &Path) -> Result<(), String> {
    let file = File::create(dest).map_err(|e| e.to_string())?;
    let enc = GzEncoder::new(file, Compression::default());
    let mut tar = tar::Builder::new(enc);
    if src_dir.exists() {
        // append directory contents; ignore failures on special files
        tar.append_dir_all(".", src_dir)
            .map_err(|e| e.to_string())?;
    }
    let enc = tar.into_inner().map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn run_tokei(workdir: &Path) -> Result<(String, Option<i64>, Option<i64>), String> {
    let output = Command::new("tokei")
        .arg("--output")
        .arg("json")
        .arg(workdir)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }
    let json_str = String::from_utf8_lossy(&output.stdout).to_string();
    let (files, loc) = parse_tokei_totals(&json_str);
    Ok((json_str, files, loc))
}

pub fn parse_tokei_totals(json_str: &str) -> (Option<i64>, Option<i64>) {
    let v: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return (None, None),
    };
    // tokei json output: { "Total": { "code": N, "blanks":..,"comments":..,"children":{Lang:{reports:[...]}} } , "Rust": {...}, ...}
    if let Some(total) = v.get("Total").or_else(|| v.get("total")) {
        let code = total.get("code").and_then(|x| x.as_i64());
        // files count: sum reports lengths across languages
        let mut files: i64 = 0;
        if let Some(obj) = v.as_object() {
            for (k, lang) in obj {
                if k.eq_ignore_ascii_case("total") {
                    continue;
                }
                if let Some(reports) = lang.get("reports").and_then(|r| r.as_array()) {
                    files += reports.len() as i64;
                }
            }
        }
        return (Some(files), code);
    }
    (None, None)
}

fn rough_counts(dir: &Path) -> (i64, i64) {
    let mut files = 0i64;
    let mut loc = 0i64;
    if let Ok(entries) = walkdir(dir) {
        for p in entries {
            if p.is_file() {
                files += 1;
                if let Ok(s) = std::fs::read_to_string(&p) {
                    loc += s.lines().count() as i64;
                }
            }
        }
    }
    (files, loc)
}

fn walkdir(dir: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            out.extend(walkdir(&p)?);
        } else {
            out.push(p);
        }
    }
    Ok(out)
}

/// Review F2: the 200-oracle now runs through the shared net.rs SSRF
/// machinery (manual validated redirects, resolved-IP pinning, `is_public_ip`
/// on every hop). Raw reqwest with default redirect-following let a lane site
/// 302 the orchestrator at internal/metadata endpoints; only public
/// destinations count as passing now.
pub async fn check_http_200(url: &str) -> bool {
    check_http_200_policy(url, false).await
}

/// Same oracle with the test-only loopback escape hatch (integration tests
/// point lane URLs at a local server). Production callers use
/// `check_http_200`.
pub async fn check_http_200_policy(url: &str, allow_loopback: bool) -> bool {
    crate::net::fetch_public_200(url, allow_loopback).await
}

/// F6: the final HTTP status behind the same SSRF-safe policy, for callers
/// that must distinguish an auth wall from an unreachable server.
pub async fn fetch_public_status(url: &str, allow_loopback: bool) -> Result<u16, String> {
    crate::net::fetch_public_status(url, allow_loopback).await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    #[test]
    fn parse_tokei_totals_reads_the_total_block() {
        let json = serde_json::json!({
            "Total": {"code": 42},
            "Rust": {"reports": [1, 2, 3]},
            "Css": {"reports": [1]}
        })
        .to_string();
        let (files, loc) = parse_tokei_totals(&json);
        assert_eq!(files, Some(4));
        assert_eq!(loc, Some(42));
        // unparsable input degrades to (None, None)
        assert_eq!(parse_tokei_totals("not json"), (None, None));
    }

    #[test]
    fn rough_counts_walks_the_lane_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), "x\n").unwrap();
        let (files, loc) = rough_counts(dir.path());
        assert_eq!(files, 2);
        assert_eq!(loc, 3);
    }
}
