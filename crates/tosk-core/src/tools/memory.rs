use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, io_error, str_arg};
use crate::config::Dirs;
use crate::memory::{self, Scope};
use crate::types::ToolSpec;

const DESCRIPTION: &str = "Save, read, list and delete notes that outlive the session. \
Notes in scope `global` are seen by every session, notes in scope `project` by sessions in the same project. \
Save facts that will matter in later sessions, such as user preferences and corrections (`global`) \
or project decisions and context not visible in the code (`project`). \
Don't save what the repository or the conversation already holds. \
Update an existing note instead of adding a near duplicate, and delete a note that turned out wrong.";

pub struct MemoryTool {
    dirs: Dirs,
}

impl MemoryTool {
    /// Creates the `memory` tool.
    ///
    /// - `dirs`: tosk and user home directories.
    /// - returns: new `MemoryTool`.
    pub fn new(dirs: Dirs) -> Self {
        Self { dirs }
    }

    /// Lists the notes of one scope or of both.
    ///
    /// - `scope`: scope to list, both when `None`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: one line per note, or `(no notes)`.
    async fn list(&self, scope: Option<Scope>, ctx: &ToolContext) -> Result<String, ToolError> {
        let scopes = match scope {
            Some(scope) => vec![scope],
            None => vec![Scope::Global, Scope::Project],
        };
        let mut lines = Vec::new();
        for scope in scopes {
            let dir = memory::dir(&self.dirs, scope, &ctx.workspace);
            for note in memory::list(&dir, scope).await {
                lines.push(format!(
                    "{}/{}: {}",
                    scope.as_str(),
                    note.name,
                    note.description
                ));
            }
        }
        if lines.is_empty() {
            return Ok("(no notes)".into());
        }
        Ok(lines.join("\n"))
    }
}

#[async_trait]
impl Tool for MemoryTool {
    /// Describes the `memory` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["write", "read", "list", "delete"]},
                    "scope": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "description": "Note scope. Optional for `list`, which then lists both."
                    },
                    "name": {
                        "type": "string",
                        "description": "Note name, 1 to 64 characters from a-z, 0-9 and -."
                    },
                    "description": {
                        "type": "string",
                        "description": "One line shown in the system prompt of later sessions, for `write`."
                    },
                    "content": {"type": "string", "description": "Note text, for `write`."}
                },
                "required": ["action"]
            }),
        }
    }

    /// Runs a memory action.
    ///
    /// - `args`: `{action, scope?, name?, description?, content?}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: action result text or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let action = str_arg(&args, "action")?;
        if action == "list" {
            return self.list(scope_arg(&args)?, ctx).await;
        }
        let scope =
            scope_arg(&args)?.ok_or_else(|| ToolError::InvalidArgs("missing `scope`".into()))?;
        let name = str_arg(&args, "name")?;
        let dir = memory::dir(&self.dirs, scope, &ctx.workspace);
        let id = format!("{}/{name}", scope.as_str());
        let missing = || ToolError::InvalidArgs(format!("no note {id}"));
        match action {
            "write" => {
                let description = str_arg(&args, "description")?;
                let content = str_arg(&args, "content")?;
                memory::write(&dir, name, description, content)
                    .await
                    .map_err(io_error)?;
                Ok(format!("saved {id}"))
            }
            "read" => {
                let (description, content) = memory::read(&dir, name)
                    .await
                    .map_err(io_error)?
                    .ok_or_else(missing)?;
                Ok(format!("{description}\n\n{content}"))
            }
            "delete" => {
                if memory::delete(&dir, name).await.map_err(io_error)? {
                    Ok(format!("deleted {id}"))
                } else {
                    Err(missing())
                }
            }
            other => Err(ToolError::InvalidArgs(format!("unknown action `{other}`"))),
        }
    }
}

/// Reads the optional `scope` argument.
///
/// - `args`: JSON arguments.
/// - returns: scope if given, or `ToolError::InvalidArgs` for an unknown one.
fn scope_arg(args: &Value) -> Result<Option<Scope>, ToolError> {
    match args.get("scope") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|_| ToolError::InvalidArgs(format!("unknown scope {value}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    struct Fixture {
        _home: tempfile::TempDir,
        _ws: tempfile::TempDir,
        dirs: Dirs,
        ctx: ToolContext,
        tool: MemoryTool,
    }

    fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            tosk_home: home.path().to_path_buf(),
            user_home: None,
        };
        let ctx = ToolContext {
            workspace: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            backups: None,
        };
        Fixture {
            tool: MemoryTool::new(dirs.clone()),
            _home: home,
            _ws: ws,
            dirs,
            ctx,
        }
    }

    impl Fixture {
        async fn call(&self, args: Value) -> Result<String, ToolError> {
            self.tool.call(args, &self.ctx).await
        }

        fn dir(&self, scope: Scope) -> std::path::PathBuf {
            memory::dir(&self.dirs, scope, &self.ctx.workspace)
        }
    }

    fn invalid(result: Result<String, ToolError>) -> String {
        match result {
            Err(ToolError::InvalidArgs(message)) => message,
            other => panic!("expected InvalidArgs, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_read_and_delete_note() {
        let f = fixture();
        let saved = f
            .call(json!({"action": "write", "scope": "project", "name": "db", "description": "uses sqlite", "content": "WAL mode"}))
            .await
            .unwrap();
        assert_eq!(saved, "saved project/db");
        assert!(f.dir(Scope::Project).join("db.md").is_file());
        assert!(!f.dir(Scope::Global).exists());
        let read = f
            .call(json!({"action": "read", "scope": "project", "name": "db"}))
            .await
            .unwrap();
        assert_eq!(read, "uses sqlite\n\nWAL mode");
        let deleted = f
            .call(json!({"action": "delete", "scope": "project", "name": "db"}))
            .await
            .unwrap();
        assert_eq!(deleted, "deleted project/db");
        assert!(!f.dir(Scope::Project).join("db.md").exists());
    }

    #[tokio::test]
    async fn missing_note_is_invalid_args() {
        let f = fixture();
        for action in ["read", "delete"] {
            let message = invalid(
                f.call(json!({"action": action, "scope": "global", "name": "none"}))
                    .await,
            );
            assert_eq!(message, "no note global/none");
        }
    }

    #[tokio::test]
    async fn list_shows_one_or_both_scopes() {
        let f = fixture();
        assert_eq!(
            f.call(json!({"action": "list"})).await.unwrap(),
            "(no notes)"
        );
        for (scope, name) in [("project", "b"), ("global", "z"), ("global", "a")] {
            f.call(json!({"action": "write", "scope": scope, "name": name, "description": format!("{name} fact"), "content": "x"}))
                .await
                .unwrap();
        }
        assert_eq!(
            f.call(json!({"action": "list"})).await.unwrap(),
            "global/a: a fact\nglobal/z: z fact\nproject/b: b fact"
        );
        assert_eq!(
            f.call(json!({"action": "list", "scope": "project"}))
                .await
                .unwrap(),
            "project/b: b fact"
        );
    }

    #[tokio::test]
    async fn bad_arguments_are_invalid_args() {
        let f = fixture();
        let message = invalid(
            f.call(json!({"action": "write", "scope": "global", "name": "../x", "description": "d", "content": "c"}))
                .await,
        );
        assert!(message.contains("invalid note name"), "{message}");
        invalid(f.call(json!({"action": "read", "name": "x"})).await);
        invalid(
            f.call(json!({"action": "read", "scope": "team", "name": "x"}))
                .await,
        );
        invalid(f.call(json!({"action": "list", "scope": 1})).await);
        invalid(
            f.call(json!({"action": "write", "scope": "global", "name": "x"}))
                .await,
        );
        invalid(
            f.call(json!({"action": "forget", "scope": "global", "name": "x"}))
                .await,
        );
        invalid(f.call(json!({})).await);
        assert!(!f.dirs.tosk_home.join("x.md").exists());
        assert!(!Path::new(&f.dir(Scope::Global)).exists());
    }
}
