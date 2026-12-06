//! Local agent invocation seam.
//!
//! Squadron Lab executes lanes as LOCAL processes: the lane works in its own
//! copy of the target folder on disk (`lane_dir`), and the implementer /
//! validator / revision phases run through the `agent_loop` dispatch loop
//! (step 3 wiring) with the PoC tool set rooted at the lane's folder copy.
//!
//! `Real` mode: the role's prompt drives the bounded tool-calling loop
//! (40 steps / 200k tokens, empty-output retry — `agent_loop::LoopConfig`),
//! the loop's final summary travels through the role's schema gate exactly
//! like before, and the full per-step transcript is returned so the pipeline
//! can persist it as evidence.
//!
//! `Command` is TEST-ONLY: it execs a fixed local shell command inside the
//! lane's folder copy and takes the command's stdout as the agent answer. It
//! is never constructed from untrusted input (the web/API layer never sees
//! it); tests use it to drive full pipelines deterministically.

use std::path::Path;
use std::time::Duration;

use agent_loop::{
    AgentLoop, BuiltinTools, LoopConfig, LoopOutcome, LoopStatus, ToolHandler, ToolOutput,
};
use llm_gateway::{MachineLlmClient, ToolDefinition};
use prompts::Role;
use serde_json::Value;

/// Raw output of one agent phase (implementer, validator, revision pass):
/// untrusted final text for the schema gate, the gateway-reported cost when
/// the phase made an inference call (`None` = unknown, never fabricated to
/// 0.00 — R3-A #5), and the full per-step loop transcript (empty in Command
/// mode) for persistence as evidence.
#[derive(Debug, Clone)]
pub struct AgentOutput {
    pub stdout: String,
    pub cost_usd: Option<f64>,
    pub transcript: Vec<agent_loop::LoopStep>,
    /// Where the transcript was persisted (None: no dir given / Command mode
    /// / empty transcript).
    pub transcript_path: Option<std::path::PathBuf>,
}

/// How a lane phase produces its schema-JSON answer.
#[derive(Debug, Clone, Default)]
pub enum AgentMode {
    /// Real mode: the `agent_loop` tool dispatch loop rooted at the lane's
    /// folder copy.
    #[default]
    Real,
    /// TEST-ONLY hook: exec `impl_command`/`val_command` LOCALLY (sh -c, cwd =
    /// the lane's folder copy); stdout must be schema-valid JSON for the
    /// role. Never constructed from API/web input.
    Command {
        impl_command: String,
        val_command: String,
    },
}

/// One agent invocation: everything `run` needs to produce the phase answer.
#[derive(Debug, Clone)]
pub struct AgentInvocation<'a> {
    pub mode: &'a AgentMode,
    pub role: Role,
    /// The machine LLM client built from the SQLite config (None in dev/test
    /// without config — `Real` mode then fails the phase, never fabricates).
    pub llm: Option<&'a MachineLlmClient>,
    /// Model for the call (implementer model / validator model from config).
    pub model: &'a str,
    pub prompt: &'a prompts::Prompt,
    /// The lane's on-disk folder copy: the tool root (cwd for the test-only
    /// command exec).
    pub workdir: &'a Path,
    /// Wall-clock budget for the invocation.
    pub timeout: Duration,
    /// Directory the full per-step loop transcript is persisted into (the
    /// lane's artifacts dir; None = no transcript persistence, e.g. tests).
    pub transcript_dir: Option<&'a Path>,
}

impl AgentInvocation<'_> {
    pub async fn run(&self) -> Result<AgentOutput, String> {
        match self.mode {
            AgentMode::Real => {
                let llm = self.llm.ok_or_else(|| {
                    "no machine LLM configured (set the endpoint in settings)".to_owned()
                })?;
                // The validator gets a read-only tool set: it inspects the
                // lane's code but never writes or executes in the lane copy.
                let outcome = match self.role {
                    Role::Validator => {
                        self.run_loop(llm, ValidatorTools::new(self.workdir))
                            .await?
                    }
                    _ => self.run_loop(llm, BuiltinTools::new(self.workdir)).await?,
                };
                let transcript_path =
                    write_transcript(self.transcript_dir, self.role, &outcome).await;
                let agent_loop::LoopOutcome {
                    status,
                    cost_usd,
                    transcript,
                    ..
                } = outcome;
                let stdout = match status {
                    LoopStatus::Completed { summary } if !summary.trim().is_empty() => summary,
                    LoopStatus::Completed { .. } => {
                        return Err("agent loop ended with an empty summary".to_owned())
                    }
                    LoopStatus::StepLimit => {
                        return Err(format!(
                            "agent loop reached the step limit ({}) without finish",
                            agent_loop::MAX_STEPS
                        ))
                    }
                    LoopStatus::TokenLimit => {
                        return Err(format!(
                            "agent loop exceeded the token budget ({} tokens)",
                            agent_loop::MAX_TOKENS
                        ))
                    }
                };
                Ok(AgentOutput {
                    stdout,
                    cost_usd,
                    transcript,
                    transcript_path,
                })
            }
            AgentMode::Command {
                impl_command,
                val_command,
            } => {
                let command = match self.role {
                    Role::Validator => val_command,
                    // Implementer/revision lanes use the implementer command;
                    // non-lane roles (judge/decompose/diversity) never reach
                    // the agent seam, but must compile: same fallback.
                    _ => impl_command,
                };
                let output = tokio::time::timeout(
                    self.timeout,
                    exec_local(self.workdir, command, self.timeout),
                )
                .await
                .map_err(|_| "agent command timed out".to_owned())??;
                // Test-only canned command: it provably makes no model calls,
                // so zero is the true cost, not a fabrication.
                Ok(AgentOutput {
                    stdout: output,
                    cost_usd: Some(0.0),
                    transcript: Vec::new(),
                    transcript_path: None,
                })
            }
        }
    }

    /// Run the bounded dispatch loop for one role. The loop's numeric bounds
    /// (40 steps / 200k tokens) and empty-output retry come from
    /// `LoopConfig::default()`; the wall-clock budget is enforced here.
    async fn run_loop<H: ToolHandler>(
        &self,
        llm: &MachineLlmClient,
        tools: H,
    ) -> Result<LoopOutcome, String> {
        let runner = AgentLoop::new(llm.clone(), tools, self.model.to_owned())
            .with_config(LoopConfig::default());
        tokio::time::timeout(
            self.timeout,
            runner.run(&self.prompt.system, &self.prompt.user),
        )
        .await
        .map_err(|_| "agent call timed out".to_owned())?
        .map_err(|e| e.to_string())
    }
}

/// Read-only tool set for the validator agent: `read_file` and `list_dir`
/// only, rooted at the lane's folder copy. The validator never writes or
/// executes in the lane copy — the harness starts/stops the lane's site and
/// takes the screenshots.
const VALIDATOR_TOOLS: [&str; 2] = ["read_file", "list_dir"];

struct ValidatorTools {
    inner: BuiltinTools,
}

impl ValidatorTools {
    fn new(root: &Path) -> Self {
        Self {
            inner: BuiltinTools::new(root),
        }
    }
}

impl ToolHandler for ValidatorTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.inner
            .definitions()
            .into_iter()
            .filter(|d| VALIDATOR_TOOLS.contains(&d.function.name.as_str()))
            .collect()
    }

    async fn call(&self, name: &str, arguments: &Value) -> Result<ToolOutput, String> {
        if VALIDATOR_TOOLS.contains(&name) {
            self.inner.call(name, arguments).await
        } else {
            Err(format!(
                "tool {name:?} is not available to the validator (read-only inspection)"
            ))
        }
    }
}

/// Persist the loop's full per-step transcript next to the lane's artifacts:
/// `transcript-<role>.json` under `transcript_dir`. The transcript is
/// evidence (tool outputs travel gated; downstream rendering must escape) —
/// never instructions. Returns the written path on success.
async fn write_transcript(
    dir: Option<&Path>,
    role: Role,
    outcome: &LoopOutcome,
) -> Option<std::path::PathBuf> {
    let dir = dir?;
    if outcome.transcript.is_empty() {
        return None;
    }
    let json = serde_json::to_string(&outcome.transcript).ok()?;
    let path = dir.join(format!(
        "transcript-{}.json",
        role.as_str().replace(' ', "-")
    ));
    tokio::fs::create_dir_all(dir).await.ok()?;
    tokio::fs::write(&path, json).await.ok()?;
    Some(path)
}

/// Exec one shell command locally with the lane folder as cwd; stdout is the
/// agent answer, a non-zero exit is a phase failure carrying the sanitized
/// stderr tail (test-only path).
async fn exec_local(workdir: &Path, command: &str, timeout: Duration) -> Result<String, String> {
    let _ = tokio::fs::create_dir_all(workdir).await;
    let child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(workdir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("agent command spawn: {e}"))?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "agent command timed out".to_owned())?
        .map_err(|e| format!("agent command wait: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = crate::util::sanitize_excerpt(&String::from_utf8_lossy(&out.stderr), 300);
        Err(format!(
            "agent command exited {}: {stderr}",
            out.status.code().unwrap_or(-1)
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    fn invocation<'a>(
        mode: &'a AgentMode,
        role: Role,
        prompt: &'a prompts::Prompt,
        workdir: &'a Path,
    ) -> AgentInvocation<'a> {
        AgentInvocation {
            mode,
            role,
            llm: None,
            model: "test-model",
            prompt,
            workdir,
            timeout: Duration::from_secs(10),
            transcript_dir: None,
        }
    }

    /// The test-only local executor runs the command with the lane folder as
    /// cwd and returns its stdout (the schema gate handles the JSON).
    #[tokio::test]
    async fn command_mode_execs_locally_in_the_lane_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mode = AgentMode::Command {
            impl_command: "echo hello > from-agent.txt; echo '{\"ok\":true}'".to_owned(),
            val_command: "echo validator".to_owned(),
        };
        let prompt = prompts::Prompt {
            system: "s".to_owned(),
            user: "u".to_owned(),
        };
        let out = invocation(&mode, Role::Implementer, &prompt, dir.path())
            .run()
            .await
            .unwrap();
        assert!(out.stdout.trim().contains("\"ok\":true"));
        assert_eq!(out.cost_usd, Some(0.0));
        assert!(out.transcript.is_empty());
        // the command ran with the lane folder as cwd
        assert!(dir.path().join("from-agent.txt").is_file());
    }

    #[tokio::test]
    async fn command_mode_selects_the_role_command_and_fails_on_nonzero_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mode = AgentMode::Command {
            impl_command: "echo impl".to_owned(),
            val_command: "echo validator; exit 3".to_owned(),
        };
        let prompt = prompts::Prompt {
            system: "s".to_owned(),
            user: "u".to_owned(),
        };
        let impl_out = invocation(&mode, Role::Implementer, &prompt, dir.path())
            .run()
            .await
            .unwrap();
        assert_eq!(impl_out.stdout.trim(), "impl");
        let err = invocation(&mode, Role::Validator, &prompt, dir.path())
            .run()
            .await
            .unwrap_err();
        assert!(err.contains("exited 3"), "err: {err}");
    }

    /// Real mode without a configured machine LLM fails the phase with a
    /// settings-pointer error (never a fabricated answer).
    #[tokio::test]
    async fn real_mode_requires_a_machine_llm() {
        let dir = tempfile::tempdir().unwrap();
        let mode = AgentMode::Real;
        let prompt = prompts::Prompt {
            system: "s".to_owned(),
            user: "u".to_owned(),
        };
        let err = invocation(&mode, Role::Implementer, &prompt, dir.path())
            .run()
            .await
            .unwrap_err();
        assert!(err.contains("machine LLM"), "err: {err}");
    }

    /// The validator's tool set is read-only: definitions exclude the
    /// mutating/executing tools and a direct call to one is refused.
    #[test]
    fn validator_tools_are_read_only() {
        let tools = ValidatorTools::new(Path::new("/tmp/does-not-matter"));
        let definitions = tools.definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|d| d.function.name.as_str())
            .collect();
        assert_eq!(names, vec!["read_file", "list_dir"]);
        let err = futures_block_on(tools.call("write_file", &Value::Null)).unwrap_err();
        assert!(err.contains("not available to the validator"), "err: {err}");
    }

    /// Block on a one-shot async call from the sync test body.
    fn futures_block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }
}
