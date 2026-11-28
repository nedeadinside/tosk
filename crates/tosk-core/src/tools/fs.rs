use std::path::Path;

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
        backup(ctx, &path).await?;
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
                backup(ctx, &path).await?;
                tokio::fs::write(&path, text.replacen(old, new, 1)).await?;
                Ok(format!("edited {raw}"))
            }
            n => Err(ToolError::InvalidArgs(format!(
                "`old` matches {n} times in {raw}"
            ))),
        }
    }
}

/// Backs up a file before a tool changes it, if the context has backups.
///
/// - `ctx`: tool context.
/// - `path`: resolved file path.
/// - returns: unit or `ToolError::Backup`.
async fn backup(ctx: &ToolContext, path: &Path) -> Result<(), ToolError> {
    match &ctx.backups {
        Some(backups) => backups.save(path).await.map_err(ToolError::Backup),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, SessionError, SessionStore};
    use crate::testing::open_store;
    use crate::types::{Message, RewindMode, SessionId};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    struct Backed {
        _db: TempDir,
        _dir: TempDir,
        store: Arc<SessionStore>,
        session: Session,
        ctx: ToolContext,
    }

    async fn backed() -> Backed {
        let db = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(db.path()).await;
        let mut session = store
            .create(SessionId::new(), dir.path().to_path_buf())
            .await
            .unwrap();
        let message = session
            .append(Message::User { text: "go".into() })
            .await
            .unwrap();
        let ctx = ToolContext {
            workspace: session.workspace().to_path_buf(),
            cancel: CancellationToken::new(),
            backups: Some(session.backups(message)),
        };
        Backed {
            _db: db,
            _dir: dir,
            store,
            session,
            ctx,
        }
    }

    impl Backed {
        fn path(&self, name: &str) -> PathBuf {
            self.ctx.workspace.join(name)
        }

        async fn restore(&mut self) -> Vec<PathBuf> {
            self.session
                .rewind(0, RewindMode::Files)
                .await
                .unwrap()
                .files
        }
    }

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        ToolContext {
            workspace: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            backups: None,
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

    #[tokio::test]
    async fn write_backs_up_existing_and_new_files() {
        let mut b = backed().await;
        std::fs::write(b.path("a.txt"), "old").unwrap();
        WriteFile
            .call(json!({"path": "a.txt", "content": "new"}), &b.ctx)
            .await
            .unwrap();
        WriteFile
            .call(json!({"path": "d/e.txt", "content": "x"}), &b.ctx)
            .await
            .unwrap();

        let files = b.restore().await;

        assert_eq!(files, vec![b.path("a.txt"), b.path("d/e.txt")]);
        assert_eq!(std::fs::read_to_string(b.path("a.txt")).unwrap(), "old");
        assert!(!b.path("d/e.txt").exists());
        assert!(b.path("d").is_dir());
    }

    #[tokio::test]
    async fn write_keeps_first_backup_of_turn() {
        let mut b = backed().await;
        std::fs::write(b.path("a.txt"), "v0").unwrap();
        for content in ["v1", "v2"] {
            WriteFile
                .call(json!({"path": "a.txt", "content": content}), &b.ctx)
                .await
                .unwrap();
        }

        assert_eq!(b.restore().await, vec![b.path("a.txt")]);
        assert_eq!(std::fs::read_to_string(b.path("a.txt")).unwrap(), "v0");
    }

    #[tokio::test]
    async fn edit_backs_up_before_change() {
        let mut b = backed().await;
        std::fs::write(b.path("a.txt"), "one two").unwrap();
        EditFile
            .call(json!({"path": "a.txt", "old": "two", "new": "2"}), &b.ctx)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(b.path("a.txt")).unwrap(), "one 2");

        assert_eq!(b.restore().await, vec![b.path("a.txt")]);
        assert_eq!(std::fs::read_to_string(b.path("a.txt")).unwrap(), "one two");
    }

    #[tokio::test]
    async fn edit_without_single_match_skips_backup() {
        let mut b = backed().await;
        std::fs::write(b.path("a.txt"), "x x").unwrap();
        for old in ["y", "x"] {
            let err = EditFile
                .call(json!({"path": "a.txt", "old": old, "new": "z"}), &b.ctx)
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{old}");
        }

        assert!(b.restore().await.is_empty());
    }

    #[tokio::test]
    async fn read_does_not_back_up() {
        let mut b = backed().await;
        std::fs::write(b.path("a.txt"), "x").unwrap();
        ReadFile
            .call(json!({"path": "a.txt"}), &b.ctx)
            .await
            .unwrap();

        assert!(b.restore().await.is_empty());
    }

    #[tokio::test]
    async fn backup_failure_leaves_file_untouched() {
        let b = backed().await;
        std::fs::write(b.path("a.txt"), "one two").unwrap();
        b.store.close().await;

        let err = WriteFile
            .call(json!({"path": "d/e.txt", "content": "x"}), &b.ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Backup(SessionError::Db(_))));
        assert!(err.to_string().starts_with("backup failed: "), "{err}");
        assert!(!b.path("d").exists());

        let err = EditFile
            .call(json!({"path": "a.txt", "old": "two", "new": "2"}), &b.ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Backup(_)));
        assert_eq!(std::fs::read_to_string(b.path("a.txt")).unwrap(), "one two");
    }
}
