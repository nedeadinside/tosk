use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::PromptsSettings;

const SYSTEM_FILE: &str = "system.md";
const COMPACTION_FILE: &str = "compaction.md";

#[derive(Debug, Clone)]
pub struct Prompts {
    dir: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum PromptError {
    #[error("prompt file missing: {}", .0.display())]
    Missing(PathBuf),
    #[error("prompt io: {0}")]
    Io(#[from] std::io::Error),
}

impl Prompts {
    /// Creates prompts from a prompts directory.
    ///
    /// - `settings`: prompts settings.
    /// - returns: `Prompts` or `PromptError`.
    pub fn new(settings: &PromptsSettings) -> Result<Self, PromptError> {
        for name in [SYSTEM_FILE, COMPACTION_FILE] {
            let path = settings.dir.join(name);
            if !path.is_file() {
                return Err(PromptError::Missing(path));
            }
        }
        Ok(Self {
            dir: settings.dir.clone(),
        })
    }

    /// Reads the system prompt for a workspace.
    ///
    /// - `workspace`: session workspace path.
    /// - returns: prompt text or `PromptError`.
    pub async fn system_prompt(&self, workspace: &Path) -> Result<String, PromptError> {
        let text = read(self.dir.join(SYSTEM_FILE)).await?;
        Ok(text.replace("{workspace}", &workspace.display().to_string()))
    }

    /// Reads the compaction prompt.
    ///
    /// - returns: prompt text or `PromptError`.
    pub async fn compaction_prompt(&self) -> Result<String, PromptError> {
        read(self.dir.join(COMPACTION_FILE)).await
    }
}

/// Reads a prompt file.
///
/// - `path`: prompt file path.
/// - returns: file contents or `PromptError`.
async fn read(path: PathBuf) -> Result<String, PromptError> {
    match tokio::fs::read_to_string(&path).await {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(PromptError::Missing(path)),
        Err(e) => Err(PromptError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PromptsSettings) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SYSTEM_FILE),
            "work in {workspace}, {workspace}",
        )
        .unwrap();
        std::fs::write(dir.path().join(COMPACTION_FILE), "summarize").unwrap();
        let settings = PromptsSettings {
            dir: dir.path().to_path_buf(),
        };
        (dir, settings)
    }

    #[test]
    fn new_succeeds_when_files_exist() {
        let (_dir, settings) = setup();
        assert!(Prompts::new(&settings).is_ok());
    }

    #[test]
    fn new_reports_each_missing_file() {
        for name in [SYSTEM_FILE, COMPACTION_FILE] {
            let (dir, settings) = setup();
            let path = dir.path().join(name);
            std::fs::remove_file(&path).unwrap();
            let err = Prompts::new(&settings).unwrap_err();
            assert!(
                matches!(err, PromptError::Missing(p) if p == path),
                "{name}"
            );
        }
    }

    #[test]
    fn new_rejects_directory_in_place_of_file() {
        let (dir, settings) = setup();
        let path = dir.path().join(SYSTEM_FILE);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = Prompts::new(&settings).unwrap_err();
        assert!(matches!(err, PromptError::Missing(p) if p == path));
    }

    #[tokio::test]
    async fn system_prompt_substitutes_workspace() {
        let (_dir, settings) = setup();
        let prompts = Prompts::new(&settings).unwrap();
        let text = prompts.system_prompt(Path::new("/ws/a")).await.unwrap();
        assert_eq!(text, "work in /ws/a, /ws/a");
    }

    #[tokio::test]
    async fn compaction_prompt_is_read() {
        let (_dir, settings) = setup();
        let prompts = Prompts::new(&settings).unwrap();
        assert_eq!(prompts.compaction_prompt().await.unwrap(), "summarize");
    }

    #[tokio::test]
    async fn file_deleted_after_new_is_missing() {
        let (dir, settings) = setup();
        let prompts = Prompts::new(&settings).unwrap();
        let system = dir.path().join(SYSTEM_FILE);
        let compaction = dir.path().join(COMPACTION_FILE);
        std::fs::remove_file(&system).unwrap();
        std::fs::remove_file(&compaction).unwrap();
        let err = prompts.system_prompt(Path::new("/ws")).await.unwrap_err();
        assert!(matches!(err, PromptError::Missing(p) if p == system));
        let err = prompts.compaction_prompt().await.unwrap_err();
        assert!(matches!(err, PromptError::Missing(p) if p == compaction));
    }

    #[tokio::test]
    async fn edits_after_new_are_picked_up() {
        let (dir, settings) = setup();
        let prompts = Prompts::new(&settings).unwrap();
        assert_eq!(prompts.compaction_prompt().await.unwrap(), "summarize");
        std::fs::write(dir.path().join(SYSTEM_FILE), "now {workspace}").unwrap();
        std::fs::write(dir.path().join(COMPACTION_FILE), "shorter").unwrap();
        let text = prompts.system_prompt(Path::new("/ws")).await.unwrap();
        assert_eq!(text, "now /ws");
        assert_eq!(prompts.compaction_prompt().await.unwrap(), "shorter");
    }

    #[test]
    fn missing_error_message_shows_path() {
        let err = PromptError::Missing(PathBuf::from("/p/system.md"));
        assert_eq!(err.to_string(), "prompt file missing: /p/system.md");
    }

    #[tokio::test]
    async fn repo_prompts_dir_is_valid() {
        let settings = PromptsSettings {
            dir: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../prompts")),
        };
        let prompts = Prompts::new(&settings).unwrap();
        let text = prompts.system_prompt(Path::new("/ws")).await.unwrap();
        assert!(text.contains("/ws"));
        assert!(!text.contains("{workspace}"));
        assert!(!prompts.compaction_prompt().await.unwrap().is_empty());
    }
}
