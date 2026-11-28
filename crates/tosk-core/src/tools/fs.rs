use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, resolve, str_arg};
use crate::types::ToolSpec;

pub struct ReadFile;
pub struct WriteFile;
pub struct EditFile;

#[async_trait]
impl Tool for ReadFile {
    /// Describes the `read_file` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file from the workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the workspace."}
                },
                "required": ["path"]
            }),
        }
    }

    /// Reads a file.
    ///
    /// - `args`: `{path}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: file contents or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let path = resolve(&ctx.workspace, str_arg(&args, "path")?)?;
        Ok(tokio::fs::read_to_string(path).await?)
    }
}

#[async_trait]
impl Tool for WriteFile {
    /// Describes the `write_file` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Create or overwrite a file in the workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the workspace."},
                    "content": {"type": "string", "description": "Full file content."}
                },
                "required": ["path", "content"]
            }),
        }
    }

    /// Writes a file.
    ///
    /// - `args`: `{path, content}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: confirmation or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let raw = str_arg(&args, "path")?;
        let content = str_arg(&args, "content")?;
        let path = resolve(&ctx.workspace, raw)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&path, content).await?;
        Ok(format!("wrote {} bytes to {raw}", content.len()))
    }
}

#[async_trait]
impl Tool for EditFile {
    /// Describes the `edit_file` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace one exact occurrence of `old` with `new` in a file.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the workspace."},
                    "old": {"type": "string", "description": "Text to replace; must occur exactly once."},
                    "new": {"type": "string", "description": "Replacement text."}
                },
                "required": ["path", "old", "new"]
            }),
        }
    }

    /// Replaces one occurrence of text in a file.
    ///
    /// - `args`: `{path, old, new}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: confirmation or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let raw = str_arg(&args, "path")?;
        let old = str_arg(&args, "old")?;
        let new = str_arg(&args, "new")?;
        let path = resolve(&ctx.workspace, raw)?;
        let text = tokio::fs::read_to_string(&path).await?;
        match text.matches(old).count() {
            0 => Err(ToolError::InvalidArgs(format!("`old` not found in {raw}"))),
            1 => {
                tokio::fs::write(&path, text.replacen(old, new, 1)).await?;
                Ok(format!("edited {raw}"))
            }
            n => Err(ToolError::InvalidArgs(format!(
                "`old` matches {n} times in {raw}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        ToolContext {
            workspace: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn read_returns_contents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let out = ReadFile
            .call(json!({"path": "a.txt"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(out, "hello");
    }

    #[tokio::test]
    async fn read_missing_file_is_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = ReadFile
            .call(json!({"path": "none.txt"}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Io(_)));
    }

    #[tokio::test]
    async fn write_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let out = WriteFile
            .call(json!({"path": "a/b/c.txt", "content": "hey"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(out, "wrote 3 bytes to a/b/c.txt");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b/c.txt")).unwrap(),
            "hey"
        );
    }

    #[tokio::test]
    async fn write_outside_workspace_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let err = WriteFile
            .call(json!({"path": "../x.txt", "content": "x"}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn edit_replaces_single_match() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one two three").unwrap();
        EditFile
            .call(
                json!({"path": "a.txt", "old": "two", "new": "2"}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one 2 three"
        );
    }

    #[tokio::test]
    async fn edit_rejects_zero_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "abc").unwrap();
        let err = EditFile
            .call(json!({"path": "a.txt", "old": "x", "new": "y"}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(m) if m.contains("not found")));
    }

    #[tokio::test]
    async fn edit_rejects_two_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x x").unwrap();
        let err = EditFile
            .call(json!({"path": "a.txt", "old": "x", "new": "y"}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(m) if m.contains("matches 2 times")));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x x"
        );
    }

    #[tokio::test]
    async fn missing_or_ill_typed_args_are_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let cases: [(&dyn Tool, Value); 4] = [
            (&ReadFile, json!({})),
            (&WriteFile, json!({"path": "a.txt"})),
            (&WriteFile, json!({"path": "a.txt", "content": 5})),
            (&EditFile, json!({"path": "a.txt", "old": "x"})),
        ];
        for (tool, args) in cases {
            let err = tool.call(args.clone(), &ctx(&dir)).await.unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{args}");
        }
    }
}
