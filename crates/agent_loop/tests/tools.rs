#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

use std::time::{Duration, Instant};

use agent_loop::tools::{ToolHandler, ToolOutput};
use agent_loop::BuiltinTools;
use serde_json::{json, Value};

async fn call(tools: &BuiltinTools, name: &str, arguments: Value) -> Result<ToolOutput, String> {
    tools.call(name, &arguments).await
}

#[tokio::test]
async fn write_read_roundtrip_inside_root() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(
        &tools,
        "write_file",
        json!({"path": "a/b.txt", "content": "hello"}),
    )
    .await
    .unwrap();
    assert!(out.content.contains("wrote 5 bytes"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a/b.txt")).unwrap(),
        "hello"
    );
    let out = call(&tools, "read_file", json!({"path": "a/b.txt"}))
        .await
        .unwrap();
    assert_eq!(out.content, "hello");
    assert!(!out.truncated);
}

#[tokio::test]
async fn read_file_labels_truncation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.txt"), "x".repeat(1000)).unwrap();
    let tools = BuiltinTools::new(dir.path()).with_output_cap(16);
    let out = call(&tools, "read_file", json!({"path": "big.txt"}))
        .await
        .unwrap();
    assert!(out.truncated);
    assert!(out.content.starts_with("xxxxxxxxxxxxxxxx"));
    assert!(out
        .content
        .contains("[truncated: file content exceeded 16 bytes"));
}

#[tokio::test]
async fn read_file_rejects_escape_paths() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path());
    for bad in ["../secret.txt", "a/../../x"] {
        let error = call(&tools, "read_file", json!({"path": bad}))
            .await
            .unwrap_err();
        assert!(error.contains("not allowed"), "got for {bad}: {error}");
    }
    let error = call(&tools, "read_file", json!({"path": "/etc/passwd"}))
        .await
        .unwrap_err();
    assert!(error.contains("absolute"), "got: {error}");
}

#[tokio::test]
async fn edit_file_exact_match_success() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("code.txt"), "alpha\nbeta\ngamma\n").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(
        &tools,
        "edit_file",
        json!({"path": "code.txt", "old_string": "beta", "new_string": "BETA"}),
    )
    .await
    .unwrap();
    assert!(out.content.contains("edited"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("code.txt")).unwrap(),
        "alpha\nBETA\ngamma\n"
    );
}

#[tokio::test]
async fn edit_file_fails_loudly_on_no_match() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("code.txt"), "alpha\n").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let error = call(
        &tools,
        "edit_file",
        json!({"path": "code.txt", "old_string": "missing", "new_string": "x"}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("no exact match"), "got: {error}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("code.txt")).unwrap(),
        "alpha\n"
    );
}

#[tokio::test]
async fn edit_file_fails_loudly_on_multi_match() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("code.txt"), "a b a b a b\n").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let error = call(
        &tools,
        "edit_file",
        json!({"path": "code.txt", "old_string": "a b", "new_string": "z"}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("matches 3 times"), "got: {error}");
    // Nothing was written.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("code.txt")).unwrap(),
        "a b a b a b\n"
    );
}

#[tokio::test]
async fn edit_file_rejects_empty_old_string() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("code.txt"), "content\n").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let error = call(
        &tools,
        "edit_file",
        json!({"path": "code.txt", "old_string": "", "new_string": "z"}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("must not be empty"));
}

#[tokio::test]
async fn list_dir_reports_entries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("file.txt"), "12345").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(&tools, "list_dir", json!({})).await.unwrap();
    assert!(out.content.contains("dir  sub/"));
    assert!(out.content.contains("file file.txt (5 bytes)"));

    let empty = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(empty.path());
    let out = call(&tools, "list_dir", json!({})).await.unwrap();
    assert!(out.content.contains("(empty directory"));
}

#[tokio::test]
async fn run_cmd_captures_stdout_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(
        &tools,
        "run_cmd",
        json!({"command": "echo hi; echo err >&2"}),
    )
    .await
    .unwrap();
    assert!(!out.truncated);
    assert!(out.content.contains("--- stdout ---\nhi"));
    assert!(out.content.contains("--- stderr ---\nerr"));
    assert!(out.content.contains("exit: 0"));
}

#[tokio::test]
async fn run_cmd_runs_inside_root() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("marker.txt"), "x").unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(&tools, "run_cmd", json!({"command": "pwd && ls"}))
        .await
        .unwrap();
    assert!(out.content.contains("marker.txt"));
}

#[tokio::test]
async fn run_cmd_times_out_and_kills() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path()).with_timeout(Duration::from_millis(300));
    let started = Instant::now();
    let error = call(&tools, "run_cmd", json!({"command": "sleep 30"}))
        .await
        .unwrap_err();
    assert!(error.contains("timed out after"), "got: {error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "kill must be prompt"
    );
}

#[tokio::test]
async fn run_cmd_caps_output_with_label() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path()).with_output_cap(32);
    let out = call(&tools, "run_cmd", json!({"command": "seq 1 200"}))
        .await
        .unwrap();
    assert!(out.truncated);
    assert!(out
        .content
        .contains("[truncated: output exceeded 32 bytes]"));
    assert!(out.content.contains("exit: 0"));
    assert!(out.content.len() < 200);
}

#[tokio::test]
async fn run_cmd_reports_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let tools = BuiltinTools::new(dir.path());
    let out = call(&tools, "run_cmd", json!({"command": "exit 7"}))
        .await
        .unwrap();
    assert!(out.content.contains("exit: 7"));
    assert!(!out.truncated);
}

#[tokio::test]
async fn definitions_cover_all_poc_tools() {
    let tools = BuiltinTools::new(tempfile::tempdir().unwrap().path());
    let names: Vec<String> = tools
        .definitions()
        .iter()
        .map(|definition| definition.function.name.clone())
        .collect();
    assert_eq!(
        names,
        vec![
            "read_file",
            "write_file",
            "edit_file",
            "list_dir",
            "run_cmd",
            "finish"
        ]
    );
    for definition in tools.definitions() {
        assert_eq!(definition.function.parameters["type"], json!("object"));
    }
}
