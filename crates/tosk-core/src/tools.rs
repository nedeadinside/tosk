use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{Dirs, ToolsSettings};
use crate::session::{Backups, SessionError};
use crate::types::{ToolCall, ToolResult, ToolSpec, ToolStatus};

mod fs;
mod memory;
mod shell;
mod skill;

pub use fs::{EditFile, ReadFile, WriteFile};
pub use memory::MemoryTool;
pub use shell::Shell;
pub use skill::SkillTool;

pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    timeout: Duration,
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// Describes the tool for the model.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec;

    /// Runs the tool with model-provided arguments.
    ///
    /// - `args`: JSON arguments.
    /// - `ctx`: workspace and cancel token.
    /// - returns: output text or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError>;
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace: PathBuf,
    pub cancel: CancellationToken,
    pub backups: Option<Backups>,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("timed out")]
    Timeout,
    #[error("cancelled")]
    Cancelled,
    #[error("backup failed: {0}")]
    Backup(SessionError),
}

impl ToolRegistry {
    /// Creates a registry with the built-in tools.
    ///
    /// - `settings`: tool settings.
    /// - `dirs`: tosk and user home directories for the memory and skill tools.
    /// - returns: new `ToolRegistry`.
    pub fn new(settings: &ToolsSettings, dirs: &Dirs) -> Self {
        let mut registry = Self {
            tools: HashMap::new(),
            timeout: settings.command_timeout,
        };
        registry.register(Arc::new(ReadFile));
        registry.register(Arc::new(WriteFile));
        registry.register(Arc::new(EditFile));
        registry.register(Arc::new(Shell));
        registry.register(Arc::new(MemoryTool::new(dirs.clone())));
        registry.register(Arc::new(SkillTool::new(dirs.clone())));
        registry
    }

    /// Adds a tool under its spec name.
    ///
    /// - `tool`: tool to add.
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    /// Lists specs of all registered tools.
    ///
    /// - returns: specs sorted by name.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Runs a tool call in the session workspace.
    ///
    /// - `call`: tool name, id and arguments.
    /// - `ctx`: workspace and cancel token.
    /// - returns: `ToolResult`.
    pub async fn call(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        let (status, content) = match self.tools.get(&call.name) {
            None => (ToolStatus::Error, format!("unknown tool: {}", call.name)),
            Some(tool) => match self.run(tool.as_ref(), call, ctx).await {
                Ok(text) => (ToolStatus::Ok, text),
                Err(ToolError::Timeout) => (
                    ToolStatus::Error,
                    format!("timed out after {}s", self.timeout.as_secs_f64()),
                ),
                Err(ToolError::Cancelled) => (ToolStatus::Cancelled, "cancelled".into()),
                Err(e) => (ToolStatus::Error, e.to_string()),
            },
        };
        ToolResult {
            call_id: call.id.clone(),
            content,
            status,
        }
    }

    /// Runs a tool under the timeout and the cancel token.
    ///
    /// - `tool`: tool to run.
    /// - `call`: tool call with arguments.
    /// - `ctx`: workspace and cancel token.
    /// - returns: output text or `ToolError`.
    async fn run(
        &self,
        tool: &dyn Tool,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<String, ToolError> {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            res = tokio::time::timeout(self.timeout, tool.call(call.args.clone(), ctx)) => {
                res.unwrap_or(Err(ToolError::Timeout))
            }
        }
    }
}

/// Resolves a model-provided path inside the workspace.
///
/// - `workspace`: workspace root.
/// - `path`: relative or absolute path.
/// - returns: resolved path or `ToolError`.
fn resolve(workspace: &Path, path: &str) -> Result<PathBuf, ToolError> {
    let escape = || ToolError::InvalidArgs("path escapes workspace".into());
    let root = workspace.canonicalize()?;
    let mut lexical = PathBuf::new();
    for component in root.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other),
        }
    }
    let mut base = lexical.as_path();
    let mut tail = Vec::new();
    let real_base = loop {
        match base.canonicalize() {
            Ok(real) => break real,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if base.symlink_metadata().is_ok() {
                    return Err(escape());
                }
                let (Some(name), Some(parent)) = (base.file_name(), base.parent()) else {
                    return Err(escape());
                };
                tail.push(name);
                base = parent;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let real = tail
        .iter()
        .rev()
        .fold(real_base, |acc, name| acc.join(name));
    if real.starts_with(&root) {
        Ok(real)
    } else {
        Err(escape())
    }
}

/// Maps an io error to a tool error, `InvalidInput` becoming `ToolError::InvalidArgs`.
///
/// - `error`: io error from `memory` or `skills`.
/// - returns: `ToolError`.
fn io_error(error: io::Error) -> ToolError {
    if error.kind() == ErrorKind::InvalidInput {
        ToolError::InvalidArgs(error.to_string())
    } else {
        ToolError::Io(error)
    }
}

/// Reads a required string argument.
///
/// - `args`: JSON arguments.
/// - `key`: argument name.
/// - returns: argument value or `ToolError::InvalidArgs`.
fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs(format!("missing string argument `{key}`")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    fn registry(timeout: Duration) -> ToolRegistry {
        ToolRegistry::new(
            &ToolsSettings {
                command_timeout: timeout,
            },
            &Dirs {
                tosk_home: PathBuf::from("/nonexistent/tosk"),
                user_home: None,
            },
        )
    }

    fn ctx(workspace: &Path) -> ToolContext {
        ToolContext {
            workspace: workspace.to_path_buf(),
            cancel: CancellationToken::new(),
            backups: None,
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            args,
        }
    }

    struct Echo(&'static str);

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read_file".into(),
                description: "echo".into(),
                parameters: json!({"type": "object"}),
            }
        }

        async fn call(&self, _args: Value, _ctx: &ToolContext) -> Result<String, ToolError> {
            Ok(self.0.into())
        }
    }

    #[test]
    fn registry_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ToolRegistry>();
    }

    #[test]
    fn specs_are_sorted_and_contain_builtins() {
        let names: Vec<String> = registry(Duration::from_secs(1))
            .specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            [
                "edit_file",
                "memory",
                "read_file",
                "shell",
                "skill",
                "write_file"
            ]
        );
    }

    #[tokio::test]
    async fn register_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = registry(Duration::from_secs(1));
        reg.register(Arc::new(Echo("replaced")));
        assert_eq!(reg.specs().len(), 6);
        let res = reg
            .call(&call("read_file", json!({})), &ctx(dir.path()))
            .await;
        assert_eq!(res.status, ToolStatus::Ok);
        assert_eq!(res.content, "replaced");
        assert_eq!(res.call_id, "c1");
    }

    #[tokio::test]
    async fn unknown_tool_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let res = registry(Duration::from_secs(1))
            .call(&call("nope", json!({})), &ctx(dir.path()))
            .await;
        assert_eq!(res.status, ToolStatus::Error);
        assert_eq!(res.content, "unknown tool: nope");
    }

    #[tokio::test]
    async fn invalid_args_are_error() {
        let dir = tempfile::tempdir().unwrap();
        let res = registry(Duration::from_secs(1))
            .call(&call("read_file", json!({"path": 1})), &ctx(dir.path()))
            .await;
        assert_eq!(res.status, ToolStatus::Error);
        assert!(res.content.contains("path"), "{}", res.content);
    }

    #[tokio::test]
    async fn timeout_is_error_and_fast() {
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let res = registry(Duration::from_millis(100))
            .call(
                &call("shell", json!({"command": "sleep 5"})),
                &ctx(dir.path()),
            )
            .await;
        assert_eq!(res.status, ToolStatus::Error);
        assert_eq!(res.content, "timed out after 0.1s");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn cancel_during_call_is_cancelled_and_fast() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let token = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            token.cancel();
        });
        let start = Instant::now();
        let res = registry(Duration::from_secs(30))
            .call(&call("shell", json!({"command": "sleep 5"})), &ctx)
            .await;
        assert_eq!(res.status, ToolStatus::Cancelled);
        assert_eq!(res.content, "cancelled");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn cancel_before_call_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        ctx.cancel.cancel();
        let res = registry(Duration::from_secs(30))
            .call(
                &call("write_file", json!({"path": "a.txt", "content": "x"})),
                &ctx,
            )
            .await;
        assert_eq!(res.status, ToolStatus::Cancelled);
        assert_eq!(res.content, "cancelled");
        assert!(!dir.path().join("a.txt").exists());
    }

    #[test]
    fn io_error_maps_invalid_input_to_invalid_args() {
        let err = io_error(io::Error::new(ErrorKind::InvalidInput, "bad name"));
        assert!(matches!(err, ToolError::InvalidArgs(m) if m == "bad name"));
        let err = io_error(io::Error::new(ErrorKind::NotFound, "gone"));
        assert!(matches!(err, ToolError::Io(e) if e.kind() == ErrorKind::NotFound));
    }

    #[test]
    fn resolve_keeps_inside_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert_eq!(
            resolve(dir.path(), "a/./b/../c.txt").unwrap(),
            root.join("a/c.txt")
        );
        let abs = root.join("x.txt");
        assert_eq!(resolve(dir.path(), abs.to_str().unwrap()).unwrap(), abs);
    }

    #[test]
    fn resolve_rejects_parent_escape() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve(dir.path(), "a/../../etc/passwd").unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(m) if m == "path escapes workspace"));
    }

    #[test]
    fn resolve_rejects_absolute_outside() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve(dir.path(), "/etc/passwd").unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[test]
    fn resolve_rejects_symlink_outside() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"), dir.path().join("dangling"))
            .unwrap();
        for path in [
            "link/secret.txt",
            "link/new.txt",
            "link/a/b.txt",
            "dangling",
        ] {
            let err = resolve(dir.path(), path).unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{path}");
        }
    }
}
