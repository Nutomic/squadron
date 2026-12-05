//! Local agent invocation seam.
//!
//! Squadron Lab executes lanes as LOCAL processes: the lane works in its own
//! copy of the target folder on disk (`lane_dir`), and the implementer /
//! validator agents run through the agent loop. The `agent_loop` crate is a
//! later step — this module is the seam it will slot into.
//!
//! Step 1 keeps the existing LLM call structure: `AgentMode::Real` issues one
//! chat completion per phase through the configured machine client (config in
//! SQLite) and gates the schema-JSON answer exactly like before. The tool
//! dispatch loop arrives with `agent_loop`.
//!
//! `Command` is TEST-ONLY: it execs a fixed local shell command inside the
//! lane's folder copy and takes the command's stdout as the agent answer. It
//! is never constructed from untrusted input (the web/API layer never sees
//! it); tests use it to drive full pipelines deterministically.

use std::path::Path;
use std::time::Duration;

use llm_gateway::MachineLlmClient;
use prompts::Role;

/// Raw output of one agent phase (implementer, validator, revision pass):
/// untrusted stdout for the schema gate, plus the gateway-reported cost when
/// the phase made an inference call (`None` = unknown, never fabricated to
/// 0.00 — R3-A #5).
#[derive(Debug, Clone)]
pub struct AgentOutput {
    pub stdout: String,
    pub cost_usd: Option<f64>,
}

/// How a lane phase produces its schema-JSON answer.
#[derive(Debug, Clone, Default)]
pub enum AgentMode {
    /// Real mode: one chat completion through the configured machine client
    /// (step-1 stub for the future agent loop).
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
    /// The lane's on-disk folder copy (cwd for the test-only command exec).
    pub workdir: &'a Path,
    /// Wall-clock budget for the invocation.
    pub timeout: Duration,
}

impl AgentInvocation<'_> {
    pub async fn run(&self) -> Result<AgentOutput, String> {
        match self.mode {
            AgentMode::Real => {
                let llm = self.llm.ok_or_else(|| {
                    "no machine LLM configured (set the endpoint in settings)".to_owned()
                })?;
                let request = llm_gateway::ChatRequest::new(self.model.to_owned())
                    .system(self.prompt.system.as_str())
                    .user(self.prompt.user.as_str());
                let response = tokio::time::timeout(self.timeout, llm.chat(&request))
                    .await
                    .map_err(|_| "agent call timed out".to_owned())?
                    .map_err(|e| e.to_string())?;
                let stdout = response
                    .text()
                    .ok_or_else(|| "agent call returned empty output".to_owned())?;
                Ok(AgentOutput {
                    stdout,
                    cost_usd: response.cost_usd(),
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
                })
            }
        }
    }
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
}
