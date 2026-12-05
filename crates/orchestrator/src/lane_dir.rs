//! Per-lane folder copies of the target project.
//!
//! Squadron Lab isolation model (PoC): each lane gets its OWN copy of the
//! target folder on disk, under
//! `$SQUADRON_DATA/runs/<run_id>/lanes/<n>/`. The implementer and validator
//! agents work inside the copy; the target folder itself is never touched by
//! the agents (winner copy-back is a separate, explicitly confirmed step —
//! later work).
//!
//! Copy strategy (core decision 2): when the target folder is a git repo,
//! `git ls-files` decides what gets copied (tracked files only — build
//! outputs, `node_modules`, and `.git` never make it in); otherwise a naive
//! recursive copy excluding `node_modules`, `.git`, and `target` at any
//! depth.

use std::path::Path;

/// Directories excluded from a naive copy (any depth). `node_modules` and
/// `target` are the two giant ones; `.git` must never be copied into a lane
/// (agents would see the repo's full history as editable workdir state).
pub const EXCLUDED_DIRS: [&str; 3] = ["node_modules", ".git", "target"];

/// The lane's folder-copy path under the data root:
/// `<data_dir>/runs/<run_id>/lanes/<idx>`.
pub fn lane_dir(data_dir: &std::path::Path, run_id: &str, idx: i64) -> std::path::PathBuf {
    data_dir
        .join("runs")
        .join(run_id)
        .join("lanes")
        .join(idx.to_string())
}

/// Copy the target folder into the lane's folder copy. Fails the lane on an
/// unusable target (missing folder, unreadable git listing) — a lane that
/// never got its project cannot build anything.
pub async fn snapshot_target(target: &Path, lane_path: &Path) -> Result<(), String> {
    if !target.is_dir() {
        return Err(format!(
            "target folder is not a directory: {}",
            target.display()
        ));
    }
    tokio::fs::create_dir_all(lane_path)
        .await
        .map_err(|e| format!("lane dir {}: {e}", lane_path.display()))?;
    if target.join(".git").exists() {
        snapshot_via_git_ls_files(target, lane_path).await
    } else {
        snapshot_naive(target, lane_path).await
    }
}

/// Git-repo copy: `git ls-files -z` lists the tracked files; each is copied
/// with its full relative path. Untracked build outputs are skipped by
/// construction.
async fn snapshot_via_git_ls_files(target: &Path, lane_path: &Path) -> Result<(), String> {
    let out = tokio::process::Command::new("git")
        .arg("ls-files")
        .arg("-z")
        .current_dir(target)
        .output()
        .await
        .map_err(|e| format!("git ls-files spawn: {e}"))?;
    if !out.status.success() {
        let stderr = crate::util::sanitize_excerpt(&String::from_utf8_lossy(&out.stderr), 300);
        return Err(format!("git ls-files failed: {stderr}"));
    }
    let paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.trim().is_empty())
        .map(str::to_owned)
        .collect();
    let mut copied = 0usize;
    for rel in paths {
        // Tracked paths are git-normalized, but they are still treated as
        // untrusted data: containment before any copy.
        let Some(safe) = crate::util::safe_rel_path(&rel) else {
            continue;
        };
        let src = target.join(&safe);
        let dest = lane_path.join(&safe);
        if !src.is_file() {
            continue; // directories, broken symlinks, deletions-in-index
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("lane dir {}: {e}", parent.display()))?;
        }
        tokio::fs::copy(&src, &dest)
            .await
            .map_err(|e| format!("copy {}: {e}", safe))?;
        copied += 1;
    }
    tracing::debug!(files = copied, "lane snapshot via git ls-files");
    Ok(())
}

/// Naive copy for non-repo folders: recursive walk excluding
/// [`EXCLUDED_DIRS`] at any depth.
async fn snapshot_naive(target: &Path, lane_path: &Path) -> Result<(), String> {
    copy_tree(target, target, lane_path).await
}

async fn copy_tree(root: &Path, dir: &Path, lane_path: &Path) -> Result<(), String> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| format!("read {}: {e}", dir.display()))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("read {}: {e}", dir.display()))?
    {
        let name = entry.file_name();
        let name = name.to_string_lossy().into_owned();
        let child = dir.join(&name);
        if child.is_dir() {
            if EXCLUDED_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = match child.strip_prefix(root) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            let dest = lane_path.join(rel);
            tokio::fs::create_dir_all(&dest)
                .await
                .map_err(|e| format!("lane dir {}: {e}", dest.display()))?;
            Box::pin(copy_tree(root, &child, lane_path)).await?;
        } else if child.is_file() {
            let rel = match child.strip_prefix(root) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            let dest = lane_path.join(rel);
            tokio::fs::copy(&child, &dest)
                .await
                .map_err(|e| format!("copy {}: {e}", rel.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    fn write(path: &std::path::Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    /// A git repo target copies exactly the TRACKED files: `node_modules` and
    /// other untracked junk never make it into the lane copy.
    #[tokio::test]
    async fn git_repo_target_copies_tracked_files_only() {
        let target = tempfile::tempdir().unwrap();
        let lane = tempfile::tempdir().unwrap();
        write(&target.path().join("index.html"), "<h1>hi</h1>");
        write(&target.path().join("src/app.js"), "console.log(1)");
        write(&target.path().join("node_modules/pkg/index.js"), "junk");
        write(&target.path().join("untracked.txt"), "not tracked");
        let init = tokio::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(target.path())
            .output()
            .await
            .unwrap();
        assert!(init.status.success(), "git init must work in the test env");
        let add = tokio::process::Command::new("git")
            .args(["add", "index.html", "src/app.js"])
            .current_dir(target.path())
            .output()
            .await
            .unwrap();
        assert!(add.status.success(), "git add must work in the test env");

        snapshot_target(target.path(), lane.path()).await.unwrap();
        assert!(lane.path().join("index.html").is_file());
        assert!(lane.path().join("src/app.js").is_file());
        assert!(
            !lane.path().join("untracked.txt").exists(),
            "untracked files must not be copied in a repo target"
        );
        assert!(
            !lane.path().join("node_modules").exists(),
            "node_modules must never be copied"
        );
        assert!(
            !lane.path().join(".git").exists(),
            ".git must never be copied"
        );
    }

    /// A plain folder target uses the naive exclusion list: node_modules/.git
    /// and target dirs are skipped at ANY depth, everything else is copied.
    #[tokio::test]
    async fn plain_target_uses_the_naive_exclusion_list() {
        let target = tempfile::tempdir().unwrap();
        let lane = tempfile::tempdir().unwrap();
        write(&target.path().join("index.html"), "<h1>hi</h1>");
        write(&target.path().join("assets/style.css"), "body{}");
        write(&target.path().join("node_modules/lib/index.js"), "junk");
        write(&target.path().join("target/debug/app"), "junk");
        write(&target.path().join("nested/target/inner.txt"), "junk");

        snapshot_target(target.path(), lane.path()).await.unwrap();
        assert!(lane.path().join("index.html").is_file());
        assert!(lane.path().join("assets/style.css").is_file());
        assert!(!lane.path().join("node_modules").exists());
        assert!(!lane.path().join("target").exists());
        assert!(
            !lane.path().join("nested/target").exists(),
            "excluded dirs are skipped at any depth"
        );
    }

    /// A lane copy lands under the data root at runs/<run_id>/lanes/<idx>.
    #[test]
    fn lane_dir_is_under_the_data_root() {
        let data = std::path::Path::new("/tmp/squadron-data");
        let dir = lane_dir(data, "run-abc", 3);
        assert_eq!(
            dir,
            data.join("runs").join("run-abc").join("lanes").join("3")
        );
        assert!(dir.starts_with(data));
    }

    /// A missing target folder fails the snapshot with a clear error — the
    /// lane never starts on an empty accidental copy.
    #[tokio::test]
    async fn missing_target_fails() {
        let lane = tempfile::tempdir().unwrap();
        let err = snapshot_target(std::path::Path::new("/definitely/not/here"), lane.path())
            .await
            .unwrap_err();
        assert!(err.contains("not a directory"), "err: {err}");
    }
}
