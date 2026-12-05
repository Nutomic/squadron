use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use llm_gateway::ToolDefinition;
use serde_json::{json, Value};

use crate::tools::{ToolHandler, ToolOutput};

/// `run_cmd` timeout (Defaults 6).
pub const RUN_CMD_TIMEOUT: Duration = Duration::from_secs(120);
/// `run_cmd` output cap (Defaults 6): 256 KB, truncation labeled.
pub const RUN_CMD_OUTPUT_CAP: usize = 256 * 1024;

/// PoC reference tool set: read_file, write_file, edit_file (EXACT-MATCH
/// replace only), list_dir, run_cmd, finish. All paths are resolved INSIDE the
/// handler root (the lane's folder copy); absolute paths and `..` escapes are
/// rejected. `finish` is loop-handled (see `FINISH_TOOL`) and only advertised
/// here.
///
/// Safety note (README/backlog): run_cmd executes arbitrary commands in the
/// lane folder with a timeout and an output cap — acceptable for a local
/// experimental harness, not a sandbox.
#[derive(Debug, Clone)]
pub struct BuiltinTools {
    root: PathBuf,
    timeout: Duration,
    output_cap: usize,
}

impl BuiltinTools {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            timeout: RUN_CMD_TIMEOUT,
            output_cap: RUN_CMD_OUTPUT_CAP,
        }
    }

    /// Test knob: shrink the run_cmd timeout (the production default is 120 s).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Test knob: shrink the output cap (the production default is 256 KB).
    pub fn with_output_cap(mut self, cap: usize) -> Self {
        self.output_cap = cap;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a tool-supplied path strictly inside the root. Rejects
    /// absolute paths and `..` components BEFORE joining, so no canonicalize
    /// race can leak outside the lane copy.
    fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let rel = Path::new(raw);
        if rel.is_absolute() {
            return Err(format!(
                "path must be relative to the lane root, got absolute path {raw:?}"
            ));
        }
        if let Some(bad) = rel.components().find(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(format!(
                "path component {bad:?} is not allowed (stays inside the lane root)"
            ));
        }
        let mut resolved = self.root.clone();
        for component in rel.components() {
            if let Component::Normal(part) = component {
                resolved.push(part);
            }
        }
        Ok(resolved)
    }

    fn read_file(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "read_file requires a \"path\" string argument".to_owned())?;
        let resolved = self.resolve(path)?;
        let bytes = std::fs::read(&resolved)
            .map_err(|error| format!("read_file {path:?} failed: {error}"))?;
        let (content, truncated) = cap_bytes(&bytes, self.output_cap);
        Ok(if truncated {
            ToolOutput::truncated(format!(
                "{content}\n[truncated: file content exceeded {} bytes; showing first {} bytes]",
                self.output_cap, self.output_cap
            ))
        } else {
            ToolOutput::plain(content)
        })
    }

    fn write_file(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "write_file requires a \"path\" string argument".to_owned())?;
        let content = arguments
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "write_file requires a \"content\" string argument".to_owned())?;
        let resolved = self.resolve(path)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("write_file {path:?} failed to create parent: {error}"))?;
        }
        std::fs::write(&resolved, content)
            .map_err(|error| format!("write_file {path:?} failed: {error}"))?;
        Ok(ToolOutput::plain(format!(
            "wrote {} bytes to {path}",
            content.len()
        )))
    }

    /// EXACT-MATCH replace only: fails loudly on no-match and on ambiguous
    /// (multi-match) old_strings — never silently replaces the wrong spot.
    fn edit_file(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "edit_file requires a \"path\" string argument".to_owned())?;
        let old = arguments
            .get("old_string")
            .and_then(Value::as_str)
            .ok_or_else(|| "edit_file requires an \"old_string\" string argument".to_owned())?;
        let new = arguments
            .get("new_string")
            .and_then(Value::as_str)
            .ok_or_else(|| "edit_file requires a \"new_string\" string argument".to_owned())?;
        if old.is_empty() {
            return Err("edit_file: old_string must not be empty".to_owned());
        }
        let resolved = self.resolve(path)?;
        let content = std::fs::read_to_string(&resolved)
            .map_err(|error| format!("edit_file {path:?} failed to read: {error}"))?;
        let matches = content.matches(old).count();
        if matches == 0 {
            return Err(format!(
                "edit_file: no exact match for old_string in {path} (exact-match replace only; read the file first)"
            ));
        }
        if matches > 1 {
            return Err(format!(
                "edit_file: old_string matches {matches} times in {path}; make it unique (exact-match replace requires exactly one match)"
            ));
        }
        let updated = content.replacen(old, new, 1);
        std::fs::write(&resolved, updated)
            .map_err(|error| format!("edit_file {path:?} failed to write: {error}"))?;
        Ok(ToolOutput::plain(format!("edited {path}")))
    }

    fn list_dir(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let path = arguments.get("path").and_then(Value::as_str).unwrap_or(".");
        let resolved = self.resolve(path)?;
        let mut entries = std::fs::read_dir(&resolved)
            .map_err(|error| format!("list_dir {path:?} failed: {error}"))?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        let mut lines = Vec::new();
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                lines.push(format!("dir  {name}/"));
            } else {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                lines.push(format!("file {name} ({size} bytes)"));
            }
        }
        if lines.is_empty() {
            return Ok(ToolOutput::plain(format!("(empty directory {path})")));
        }
        let joined = lines.join("\n");
        let (content, truncated) = cap_str(&joined, self.output_cap);
        Ok(if truncated {
            ToolOutput::truncated(format!(
                "{content}\n[truncated: listing exceeded {} bytes]",
                self.output_cap
            ))
        } else {
            ToolOutput::plain(content)
        })
    }

    async fn run_cmd(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let command = arguments
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| "run_cmd requires a \"command\" string argument".to_owned())?;
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&self.root)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("run_cmd failed to spawn: {error}"))?;
        let output = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                format!(
                    "run_cmd: command timed out after {:?} and was killed",
                    self.timeout
                )
            })?
            .map_err(|error| format!("run_cmd failed: {error}"))?;
        let code = output.status.code().unwrap_or(-1);
        let mut combined = String::new();
        if !output.stdout.is_empty() {
            combined.push_str("--- stdout ---\n");
        }
        let (stdout, stdout_cut) = cap_bytes(&output.stdout, self.output_cap);
        combined.push_str(&stdout);
        if !output.stderr.is_empty() {
            combined.push_str("\n--- stderr ---\n");
            let (stderr, _) = cap_bytes(&output.stderr, self.output_cap);
            combined.push_str(&stderr);
        }
        if stdout_cut {
            combined.push_str(&format!(
                "\n[truncated: output exceeded {} bytes]",
                self.output_cap
            ));
        }
        combined.push_str(&format!("\nexit: {code}"));
        Ok(ToolOutput {
            content: combined,
            truncated: stdout_cut,
        })
    }
}

/// Byte cap with a UTF-8-safe cut (never splits a multi-byte char).
fn cap_bytes(bytes: &[u8], cap: usize) -> (String, bool) {
    if bytes.len() <= cap {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut end = cap;
    while end > 0 && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    (String::from_utf8_lossy(&bytes[..end]).into_owned(), true)
}

fn cap_str(text: &str, cap: usize) -> (String, bool) {
    if text.len() <= cap {
        return (text.to_owned(), false);
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn param(schema: Value) -> ToolDefinition {
    ToolDefinition::function(
        schema["name"].as_str().unwrap_or_default(),
        schema["description"].as_str().unwrap_or_default(),
        schema["parameters"].clone(),
    )
}

impl ToolHandler for BuiltinTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        [
            json!({
                "name": "read_file",
                "description": "Read a text file relative to the lane root. Output is capped and truncation is labeled.",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "write_file",
                "description": "Create or overwrite a file relative to the lane root (parents are created).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "edit_file",
                "description": "Replace EXACTLY one exact occurrence of old_string with new_string in a file. Fails on no-match and on multi-match: make old_string unique.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "old_string": {"type": "string"},
                        "new_string": {"type": "string"}
                    },
                    "required": ["path", "old_string", "new_string"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "list_dir",
                "description": "List a directory relative to the lane root (name, type, size).",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": [],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "run_cmd",
                "description": "Run a shell command inside the lane root. Times out after 120s (killed); output is capped at 256KB with labeled truncation.",
                "parameters": {
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "finish",
                "description": "End the loop with a final summary of what was done.",
                "parameters": {
                    "type": "object",
                    "properties": {"summary": {"type": "string"}},
                    "required": ["summary"],
                    "additionalProperties": false
                }
            }),
        ]
        .into_iter()
        .map(param)
        .collect()
    }

    async fn call(&self, name: &str, arguments: &Value) -> Result<ToolOutput, String> {
        match name {
            "read_file" => self.read_file(arguments),
            "write_file" => self.write_file(arguments),
            "edit_file" => self.edit_file(arguments),
            "list_dir" => self.list_dir(arguments),
            "run_cmd" => self.run_cmd(arguments).await,
            // finish is executed by the loop itself (FINISH_TOOL); reaching
            // this arm means a caller bypassed the loop.
            other => Err(format!("unknown tool {other:?}")),
        }
    }
}
