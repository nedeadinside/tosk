use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, io_error, str_arg};
use crate::config::Dirs;
use crate::skills::{self, SkillInfo};
use crate::types::ToolSpec;

const DESCRIPTION: &str = "Load a skill listed in the system prompt before doing the task it describes. \
Without `file` you get its instructions and the list of its files, with `file` one of those files. \
Run the scripts of a skill with the shell tool, using the path from `Skill directory`.";

const SKILL_FILE: &str = "SKILL.md";

pub struct SkillTool {
    dirs: Dirs,
}

impl SkillTool {
    /// Creates the `skill` tool.
    ///
    /// - `dirs`: tosk and user home directories.
    /// - returns: new `SkillTool`.
    pub fn new(dirs: Dirs) -> Self {
        Self { dirs }
    }
}

#[async_trait]
impl Tool for SkillTool {
    /// Describes the `skill` tool.
    ///
    /// - returns: `ToolSpec`.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name."},
                    "file": {
                        "type": "string",
                        "description": "File of the skill, relative to its directory."
                    }
                },
                "required": ["name"]
            }),
        }
    }

    /// Loads a skill or one of its files.
    ///
    /// - `args`: `{name, file?}`.
    /// - `ctx`: workspace and cancel token.
    /// - returns: skill instructions with its file list, the file text, or `ToolError`.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let name = str_arg(&args, "name")?;
        let file = match args.get("file") {
            None | Some(Value::Null) => None,
            Some(_) => Some(str_arg(&args, "file")?),
        };
        let skill = skills::find(&self.dirs, &ctx.workspace)
            .await
            .into_iter()
            .find(|skill| skill.name == name)
            .ok_or_else(|| ToolError::InvalidArgs(format!("no skill {name}")))?;
        match file {
            Some(file) => skills::read_file(&skill, file).await.map_err(io_error),
            None => load(&skill).await,
        }
    }
}

/// Builds the text of a loaded skill.
///
/// - `skill`: skill to load.
/// - returns: skill directory, instructions and file list, or `ToolError`.
async fn load(skill: &SkillInfo) -> Result<String, ToolError> {
    let text = skills::read_file(skill, SKILL_FILE)
        .await
        .map_err(io_error)?;
    let body = skills::split_front_matter(&text).map_or(text.as_str(), |(_, body)| body);
    let mut out = format!(
        "Skill directory: {}\n\n{}\n\nFiles:",
        skill.dir.display(),
        body.trim()
    );
    for file in skills::files(skill).await.map_err(io_error)? {
        out.push('\n');
        out.push_str(&file);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use tokio_util::sync::CancellationToken;

    struct Fixture {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        ws: PathBuf,
        tool: SkillTool,
        ctx: ToolContext,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let home = base.join("home");
        let ws = base.join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        Fixture {
            tool: SkillTool::new(Dirs {
                tosk_home: base.join("tosk"),
                user_home: Some(home.clone()),
            }),
            ctx: ToolContext {
                workspace: ws.clone(),
                cancel: CancellationToken::new(),
                backups: None,
            },
            _tmp: tmp,
            home,
            ws,
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn invalid(result: Result<String, ToolError>) -> String {
        match result {
            Err(ToolError::InvalidArgs(message)) => message,
            other => panic!("expected InvalidArgs, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn load_shows_dir_instructions_and_files() {
        let f = fixture();
        let dir = f.ws.join(".agents/skills/pdf");
        write(
            &dir.join("SKILL.md"),
            "---\ndescription: Read PDFs\n---\n\n# PDF\n\nRun scripts/x.sh\n",
        );
        write(&dir.join("scripts/x.sh"), "echo");
        write(&dir.join("ref.md"), "ref");
        write(&dir.join(".hidden"), "h");
        let text = f.tool.call(json!({"name": "pdf"}), &f.ctx).await.unwrap();
        assert_eq!(
            text,
            format!(
                "Skill directory: {}\n\n# PDF\n\nRun scripts/x.sh\n\nFiles:\nref.md\nscripts/x.sh",
                dir.display()
            )
        );
    }

    #[tokio::test]
    async fn load_without_other_files_ends_with_header() {
        let f = fixture();
        let dir = f.home.join(".agents/skills/solo");
        write(&dir.join("SKILL.md"), "---\ndescription: d\n---\nbody");
        let text = f.tool.call(json!({"name": "solo"}), &f.ctx).await.unwrap();
        assert_eq!(
            text,
            format!("Skill directory: {}\n\nbody\n\nFiles:", dir.display())
        );
    }

    #[tokio::test]
    async fn file_returns_its_contents() {
        let f = fixture();
        let dir = f.ws.join(".agents/skills/pdf");
        write(&dir.join("SKILL.md"), "---\ndescription: d\n---\n");
        write(&dir.join("ref/guide.md"), "guide text");
        let text = f
            .tool
            .call(json!({"name": "pdf", "file": "ref/guide.md"}), &f.ctx)
            .await
            .unwrap();
        assert_eq!(text, "guide text");
    }

    #[tokio::test]
    async fn workspace_skill_overrides_home_skill() {
        let f = fixture();
        write(
            &f.home.join(".agents/skills/pdf/SKILL.md"),
            "---\ndescription: d\n---\nhome",
        );
        write(
            &f.ws.join(".agents/skills/pdf/SKILL.md"),
            "---\ndescription: d\n---\nlocal",
        );
        let text = f.tool.call(json!({"name": "pdf"}), &f.ctx).await.unwrap();
        assert!(text.contains("\n\nlocal\n\n"), "{text}");
    }

    #[tokio::test]
    async fn skill_added_later_is_found() {
        let f = fixture();
        assert_eq!(
            invalid(f.tool.call(json!({"name": "new"}), &f.ctx).await),
            "no skill new"
        );
        write(
            &f.ws.join(".agents/skills/new/SKILL.md"),
            "---\ndescription: d\n---\nfresh",
        );
        let text = f.tool.call(json!({"name": "new"}), &f.ctx).await.unwrap();
        assert!(text.contains("fresh"), "{text}");
    }

    #[tokio::test]
    async fn bad_files_are_invalid_args() {
        let f = fixture();
        let dir = f.ws.join(".agents/skills/pdf");
        write(&dir.join("SKILL.md"), "---\ndescription: d\n---\n");
        std::fs::write(dir.join("bin"), [0xff, 0x00]).unwrap();
        write(&f.ws.join("secret.txt"), "s");
        let call = |file: &str| f.tool.call(json!({"name": "pdf", "file": file}), &f.ctx);
        assert_eq!(invalid(call("bin").await), "not a text file");
        assert_eq!(
            invalid(call("../../../secret.txt").await),
            "path escapes skill directory"
        );
        invalid(f.tool.call(json!({"name": "pdf", "file": 1}), &f.ctx).await);
        invalid(f.tool.call(json!({}), &f.ctx).await);
        assert!(matches!(call("missing").await, Err(ToolError::Io(_))));
    }
}
