use std::process::Stdio;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::process::Command;

use super::{Tool, ToolContext, ToolError, str_arg};
use crate::types::ToolSpec;

const MAX_OUTPUT: usize = 30_000;

pub struct Shell;

#[async_trait]
impl Tool for Shell {
    /// Describes the `shell` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a shell command in the workspace with `sh -c`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command to run."}
                },
                "required": ["command"]
            }),
        }
    }

    /// Runs a shell command.
    ///
    /// - `args`: `{command}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: output and exit code or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let command = str_arg(&args, "command")?;
        let out = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&ctx.workspace)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.is_empty() {
            push_line_break(&mut text);
            text.push_str("stderr:\n");
            text.push_str(&stderr);
        }
        truncate(&mut text);
        push_line_break(&mut text);
        let code = out
            .status
            .code()
            .map_or_else(|| out.status.to_string(), |c| c.to_string());
        text.push_str(&format!("exit code: {code}"));
        Ok(text)
    }
}

/// Ends non-empty text with a newline.
///
/// - `text`: text to extend.
fn push_line_break(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
}

/// Cuts text to the output limit.
///
/// - `text`: text to cut.
fn truncate(text: &mut String) {
    if text.len() > MAX_OUTPUT {
        let end = text.floor_char_boundary(MAX_OUTPUT);
        let dropped = text.len() - end;
        text.truncate(end);
        text.push_str(&format!("\n[output truncated, {dropped} bytes omitted]"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    async fn run(dir: &tempfile::TempDir, command: &str) -> String {
        let ctx = ToolContext {
            workspace: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            backups: None,
        };
        Shell.call(json!({"command": command}), &ctx).await.unwrap()
    }

    #[tokio::test]
    async fn captures_stdout_stderr_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(&dir, "echo out; echo err >&2; exit 3").await;
        assert_eq!(out, "out\nstderr:\nerr\nexit code: 3");
    }

    #[tokio::test]
    async fn success_without_stderr() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run(&dir, "printf hi").await, "hi\nexit code: 0");
    }

    #[tokio::test]
    async fn runs_in_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(&dir, "pwd -P").await;
        let expected = dir.path().canonicalize().unwrap();
        assert_eq!(out, format!("{}\nexit code: 0", expected.display()));
    }

    #[tokio::test]
    async fn long_output_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(&dir, "printf ab; yes é | head -c 70000").await;
        assert!(out.contains("[output truncated"));
        assert!(out.ends_with("exit code: 0"));
        assert!(out.len() < MAX_OUTPUT + 200);
    }

    #[tokio::test]
    async fn missing_command_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            workspace: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            backups: None,
        };
        let err = Shell.call(json!({"cmd": "ls"}), &ctx).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }
}
