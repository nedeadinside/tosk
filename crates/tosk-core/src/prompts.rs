use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::{Dirs, InstructionsSettings, PromptsSettings};
use crate::memory::{self, MemorySnapshot, Note};
use crate::skills::{self, SkillInfo};

const SYSTEM: &str = include_str!("../prompts/system.md");

const COMPACTION: &str = include_str!("../prompts/compaction.md");

const AGENTS_FILE: &str = "AGENTS.md";

const INSTRUCTIONS_NOTE: &str =
    "Later files are more specific than earlier ones and win when they conflict.";

const SKILLS_NOTE: &str =
    "Skills available in this session. Load a skill before doing the task it describes.";

const MEMORY_NOTE: &str =
    "Notes saved in earlier sessions. Read the full note when its description is relevant.";

const NO_NOTES: &str = "(no notes)";

#[derive(Debug, Clone)]
pub struct Prompts {
    system: String,
    compaction: String,
    instructions: InstructionsSettings,
    dirs: Dirs,
}

#[derive(Debug, thiserror::Error)]
pub enum PromptError {
    #[error("prompt file missing: {}", .0.display())]
    Missing(PathBuf),
    #[error("prompt io: {0}")]
    Io(#[from] std::io::Error),
}

impl Prompts {
    /// Takes the built-in prompts and reads the configured override files.
    ///
    /// - `prompts`: prompt override settings.
    /// - `instructions`: instruction file settings.
    /// - `dirs`: tosk and user home directories for skills and memory.
    /// - returns: `Prompts` or `PromptError`.
    pub fn new(
        prompts: &PromptsSettings,
        instructions: &InstructionsSettings,
        dirs: &Dirs,
    ) -> Result<Prompts, PromptError> {
        Ok(Self {
            system: read_override(prompts.system.as_deref(), SYSTEM)?,
            compaction: read_override(prompts.compaction.as_deref(), COMPACTION)?,
            instructions: instructions.clone(),
            dirs: dirs.clone(),
        })
    }

    /// Builds the system prompt of a session from the base prompt, instruction files, skills and notes.
    ///
    /// - `workspace`: session workspace path.
    /// - returns: system prompt text.
    pub async fn system_prompt(&self, workspace: &Path) -> String {
        let files = self.instructions(workspace).await;
        let skills = skills::find(&self.dirs, workspace).await;
        let memory = memory::snapshot(&self.dirs, workspace).await;
        render(
            &self.system,
            workspace,
            &files,
            self.instructions.max_bytes,
            &skills,
            &memory,
        )
    }

    /// Returns the compaction prompt.
    ///
    /// - returns: prompt text.
    pub fn compaction_prompt(&self) -> &str {
        &self.compaction
    }

    /// Reads the instruction files of a workspace once each by canonical path.
    ///
    /// - `workspace`: session workspace path.
    /// - returns: canonical paths and contents of the readable files in order.
    async fn instructions(&self, workspace: &Path) -> Vec<(PathBuf, String)> {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for path in instruction_paths(&self.instructions.global, workspace) {
            let Ok(canonical) = tokio::fs::canonicalize(&path).await else {
                continue;
            };
            if seen.contains(&canonical) {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(&canonical).await else {
                continue;
            };
            seen.insert(canonical.clone());
            files.push((canonical, text));
        }
        files
    }
}

/// Reads an override prompt file or falls back to the built-in text.
///
/// - `path`: override file path, if configured.
/// - `builtin`: built-in prompt text.
/// - returns: prompt text or `PromptError`.
fn read_override(path: Option<&Path>, builtin: &str) -> Result<String, PromptError> {
    let Some(path) = path else {
        return Ok(builtin.to_string());
    };
    std::fs::read_to_string(path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => PromptError::Missing(path.to_path_buf()),
        _ => PromptError::Io(e),
    })
}

/// Finds the nearest directory at or above the workspace that contains `.git`.
///
/// - `workspace`: session workspace path.
/// - returns: project root, or the workspace itself without one.
pub(crate) fn project_root(workspace: &Path) -> PathBuf {
    workspace
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(workspace)
        .to_path_buf()
}

/// Lists the directories from the project root down to the workspace.
///
/// - `workspace`: session workspace path.
/// - returns: directories, project root first.
pub(crate) fn project_dirs(workspace: &Path) -> Vec<PathBuf> {
    let root = project_root(workspace);
    let mut dirs: Vec<PathBuf> = workspace
        .ancestors()
        .take_while(|dir| *dir != root)
        .map(Path::to_path_buf)
        .collect();
    dirs.push(root);
    dirs.reverse();
    dirs
}

/// Lists the instruction file candidates from the global file down to the workspace.
///
/// - `global`: global instructions file.
/// - `workspace`: session workspace path.
/// - returns: candidate paths in prompt order.
fn instruction_paths(global: &Path, workspace: &Path) -> Vec<PathBuf> {
    let mut paths = vec![global.to_path_buf()];
    paths.extend(
        project_dirs(workspace)
            .iter()
            .map(|dir| dir.join(AGENTS_FILE)),
    );
    paths
}

/// Renders the system prompt from the base text, instruction files within a byte budget, skills and notes.
///
/// - `system`: base system prompt.
/// - `workspace`: session workspace path.
/// - `files`: instruction file paths and contents in order.
/// - `max_bytes`: byte limit for all instruction contents together.
/// - `skills`: skills of the session.
/// - `memory`: notes of both scopes.
/// - returns: system prompt text.
fn render(
    system: &str,
    workspace: &Path,
    files: &[(PathBuf, String)],
    max_bytes: usize,
    skills: &[SkillInfo],
    memory: &MemorySnapshot,
) -> String {
    let base = system.replace("{workspace}", &workspace.display().to_string());
    let mut sections = Vec::new();
    sections.extend(instructions_section(files, max_bytes));
    sections.extend(skills_section(skills));
    sections.push(memory_section(memory));
    format!("{}\n\n{}\n", base.trim_end(), sections.join("\n\n"))
}

/// Renders the `# Instructions` section within a byte budget.
///
/// - `files`: instruction file paths and contents in order.
/// - `max_bytes`: byte limit for all instruction contents together.
/// - returns: section text, `None` when no file fits.
fn instructions_section(files: &[(PathBuf, String)], max_bytes: usize) -> Option<String> {
    let mut budget = max_bytes;
    let mut parts = Vec::new();
    for (path, text) in files {
        let cut = text.floor_char_boundary(budget);
        if cut == 0 && !text.is_empty() {
            break;
        }
        parts.push(format!(
            "## {}\n\n{}",
            path.display(),
            text[..cut].trim_end()
        ));
        budget -= cut;
        if cut < text.len() {
            break;
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "# Instructions\n\n{INSTRUCTIONS_NOTE}\n\n{}",
        parts.join("\n\n")
    ))
}

/// Renders the `# Skills` section.
///
/// - `skills`: skills of the session.
/// - returns: section text, `None` without skills.
fn skills_section(skills: &[SkillInfo]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let lines: Vec<String> = skills
        .iter()
        .map(|skill| format!("- {}: {}", skill.name, skill.description))
        .collect();
    Some(format!("# Skills\n\n{SKILLS_NOTE}\n\n{}", lines.join("\n")))
}

/// Renders the `# Memory` section with both scopes.
///
/// - `memory`: notes of both scopes.
/// - returns: section text.
fn memory_section(memory: &MemorySnapshot) -> String {
    format!(
        "# Memory\n\n{MEMORY_NOTE}\n\n## Global\n\n{}\n\n## Project {}\n\n{}",
        note_lines(&memory.global),
        memory.project_root.display(),
        note_lines(&memory.project)
    )
}

/// Renders notes as list lines.
///
/// - `notes`: notes of one scope.
/// - returns: one line per note, or `(no notes)`.
fn note_lines(notes: &[Note]) -> String {
    if notes.is_empty() {
        return NO_NOTES.to_string();
    }
    notes
        .iter()
        .map(|note| format!("- {}: {}", note.name, note.description))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Scope;

    fn files(items: &[(&str, &str)]) -> Vec<(PathBuf, String)> {
        items
            .iter()
            .map(|(p, t)| (PathBuf::from(p), t.to_string()))
            .collect()
    }

    fn settings(global: &Path, max_bytes: usize) -> InstructionsSettings {
        InstructionsSettings {
            global: global.to_path_buf(),
            max_bytes,
        }
    }

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    fn no_dirs() -> Dirs {
        Dirs {
            tosk_home: PathBuf::from("/nonexistent/tosk"),
            user_home: None,
        }
    }

    fn dirs(home: &Path) -> Dirs {
        Dirs {
            tosk_home: home.join("tosk"),
            user_home: Some(home.to_path_buf()),
        }
    }

    fn empty_memory(root: &str) -> MemorySnapshot {
        MemorySnapshot {
            project_root: PathBuf::from(root),
            global: Vec::new(),
            project: Vec::new(),
        }
    }

    fn memory_tail(root: &str) -> String {
        format!(
            "# Memory\n\n{MEMORY_NOTE}\n\n## Global\n\n(no notes)\n\n## Project {root}\n\n(no notes)\n"
        )
    }

    fn render_files(
        system: &str,
        workspace: &Path,
        files: &[(PathBuf, String)],
        max_bytes: usize,
    ) -> String {
        render(
            system,
            workspace,
            files,
            max_bytes,
            &[],
            &empty_memory("/p"),
        )
    }

    fn instructions(text: &str) -> &str {
        &text[..text.find("\n\n# Memory\n\n").unwrap()]
    }

    fn note(scope: Scope, name: &str, description: &str) -> Note {
        Note {
            scope,
            name: name.into(),
            description: description.into(),
        }
    }

    #[test]
    fn builtin_prompts_are_used_without_overrides() {
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &InstructionsSettings::default(),
            &no_dirs(),
        )
        .unwrap();
        assert_eq!(prompts.system, SYSTEM);
        assert_eq!(prompts.compaction_prompt(), COMPACTION);
        assert!(SYSTEM.contains("{workspace}"));
        assert!(!COMPACTION.trim().is_empty());
    }

    #[test]
    fn override_files_replace_builtin_prompts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.md"), "custom {workspace}").unwrap();
        std::fs::write(dir.path().join("c.md"), "shorter").unwrap();
        let prompts = Prompts::new(
            &PromptsSettings {
                system: Some(dir.path().join("s.md")),
                compaction: Some(dir.path().join("c.md")),
            },
            &InstructionsSettings::default(),
            &no_dirs(),
        )
        .unwrap();
        assert_eq!(prompts.system, "custom {workspace}");
        assert_eq!(prompts.compaction_prompt(), "shorter");

        let only_compaction = Prompts::new(
            &PromptsSettings {
                system: None,
                compaction: Some(dir.path().join("c.md")),
            },
            &InstructionsSettings::default(),
            &no_dirs(),
        )
        .unwrap();
        assert_eq!(only_compaction.system, SYSTEM);
        assert_eq!(only_compaction.compaction_prompt(), "shorter");
    }

    #[test]
    fn missing_override_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        for settings in [
            PromptsSettings {
                system: Some(dir.path().join("none.md")),
                compaction: None,
            },
            PromptsSettings {
                system: None,
                compaction: Some(dir.path().join("none.md")),
            },
        ] {
            let err =
                Prompts::new(&settings, &InstructionsSettings::default(), &no_dirs()).unwrap_err();
            assert!(matches!(err, PromptError::Missing(p) if p == dir.path().join("none.md")));
        }
    }

    #[test]
    fn unreadable_override_is_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let settings = PromptsSettings {
            system: Some(dir.path().to_path_buf()),
            compaction: None,
        };
        let err =
            Prompts::new(&settings, &InstructionsSettings::default(), &no_dirs()).unwrap_err();
        assert!(matches!(err, PromptError::Io(_)));
    }

    #[test]
    fn override_edited_after_new_is_not_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.md");
        std::fs::write(&path, "first").unwrap();
        let prompts = Prompts::new(
            &PromptsSettings {
                system: None,
                compaction: Some(path.clone()),
            },
            &InstructionsSettings::default(),
            &no_dirs(),
        )
        .unwrap();
        std::fs::write(&path, "second").unwrap();
        assert_eq!(prompts.compaction_prompt(), "first");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(prompts.compaction_prompt(), "first");
    }

    #[test]
    fn missing_error_message_shows_path() {
        let err = PromptError::Missing(PathBuf::from("/p/system.md"));
        assert_eq!(err.to_string(), "prompt file missing: /p/system.md");
    }

    #[test]
    fn render_without_files_has_only_memory() {
        let text = render_files(
            "work in {workspace}, {workspace}\n",
            Path::new("/ws/a"),
            &[],
            100,
        );
        assert_eq!(
            text,
            format!("work in /ws/a, /ws/a\n\n{}", memory_tail("/p"))
        );
    }

    #[test]
    fn render_lays_out_files_in_order() {
        let text = render_files(
            "base {workspace}\n",
            Path::new("/ws"),
            &files(&[("/g/AGENTS.md", "global\n"), ("/ws/AGENTS.md", "local")]),
            1000,
        );
        assert_eq!(
            text,
            format!(
                "base /ws\n\n# Instructions\n\n{INSTRUCTIONS_NOTE}\n\n## /g/AGENTS.md\n\nglobal\n\n## /ws/AGENTS.md\n\nlocal\n\n{}",
                memory_tail("/p")
            )
        );
    }

    #[test]
    fn render_cuts_crossing_file_and_drops_later_ones() {
        let text = render_files(
            "base",
            Path::new("/ws"),
            &files(&[("/a", "aaaa"), ("/b", "bbbbbb"), ("/c", "cc")]),
            7,
        );
        assert!(
            instructions(&text).ends_with("## /a\n\naaaa\n\n## /b\n\nbbb"),
            "{text}"
        );
        assert!(!text.contains("bbbb"));
        assert!(!text.contains("/c"));
    }

    #[test]
    fn render_cuts_on_char_boundary() {
        let text = render_files("base", Path::new("/ws"), &files(&[("/a", "aéb")]), 2);
        assert!(instructions(&text).ends_with("## /a\n\na"), "{text}");
        let text = render_files("base", Path::new("/ws"), &files(&[("/a", "aéb")]), 3);
        assert!(instructions(&text).ends_with("## /a\n\naé"), "{text}");
    }

    #[test]
    fn render_drops_files_after_budget_is_used() {
        let text = render_files(
            "base",
            Path::new("/ws"),
            &files(&[("/a", "aaaa"), ("/b", "bb")]),
            4,
        );
        assert!(instructions(&text).ends_with("## /a\n\naaaa"), "{text}");
        assert!(!text.contains("/b"));
        let text = render_files("base", Path::new("/ws"), &files(&[("/a", "éa")]), 1);
        assert_eq!(text, format!("base\n\n{}", memory_tail("/p")));
    }

    #[test]
    fn render_matches_spec_layout() {
        let skills = [
            SkillInfo {
                name: "git-release".into(),
                description: "Prepare release notes, version bumps and tags".into(),
                dir: PathBuf::from("/s/git-release"),
            },
            SkillInfo {
                name: "pdf".into(),
                description: "Read, fill and merge PDF files".into(),
                dir: PathBuf::from("/s/pdf"),
            },
        ];
        let memory = MemorySnapshot {
            project_root: PathBuf::from("/home/user/project"),
            global: vec![note(
                Scope::Global,
                "code-comments",
                "only one-sentence doc comments on functions",
            )],
            project: Vec::new(),
        };
        let text = render(
            "<base> {workspace}",
            Path::new("/home/user/project"),
            &files(&[
                ("/home/user/.tosk/AGENTS.md", "global"),
                ("/home/user/project/AGENTS.md", "project"),
            ]),
            1000,
            &skills,
            &memory,
        );
        let expected = format!(
            "<base> /home/user/project

# Instructions

{INSTRUCTIONS_NOTE}

## /home/user/.tosk/AGENTS.md

global

## /home/user/project/AGENTS.md

project

# Skills

Skills available in this session. Load a skill before doing the task it describes.

- git-release: Prepare release notes, version bumps and tags
- pdf: Read, fill and merge PDF files

# Memory

Notes saved in earlier sessions. Read the full note when its description is relevant.

## Global

- code-comments: only one-sentence doc comments on functions

## Project /home/user/project

(no notes)
"
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn render_lists_project_notes_and_leaves_out_empty_skills() {
        let memory = MemorySnapshot {
            project_root: PathBuf::from("/r"),
            global: Vec::new(),
            project: vec![
                note(Scope::Project, "a", "first"),
                note(Scope::Project, "b", "second"),
            ],
        };
        let text = render("base", Path::new("/r"), &[], 10, &[], &memory);
        assert_eq!(
            text,
            format!(
                "base\n\n# Memory\n\n{MEMORY_NOTE}\n\n## Global\n\n(no notes)\n\n## Project /r\n\n- a: first\n- b: second\n"
            )
        );
        assert!(!text.contains("# Skills"));
        assert!(!text.contains("# Instructions"));
    }

    #[test]
    fn project_root_is_nearest_git_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path());
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(project_root(&nested), nested);
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(project_root(&nested), root);
        std::fs::write(root.join("a/.git"), "gitdir: elsewhere").unwrap();
        assert_eq!(project_root(&nested), root.join("a"));
        std::fs::create_dir(nested.join(".git")).unwrap();
        assert_eq!(project_root(&nested), nested);
    }

    #[test]
    fn project_dirs_go_from_root_to_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path());
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(project_dirs(&nested), vec![nested.clone()]);
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(
            project_dirs(&nested),
            vec![root.clone(), root.join("a"), nested.clone()]
        );
        assert_eq!(project_dirs(&root), vec![root.clone()]);
    }

    #[test]
    fn instruction_paths_go_from_global_to_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path());
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        let global = Path::new("/g/AGENTS.md");
        assert_eq!(
            instruction_paths(global, &nested),
            vec![global.to_path_buf(), nested.join("AGENTS.md")]
        );
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(
            instruction_paths(global, &nested),
            vec![
                global.to_path_buf(),
                root.join("AGENTS.md"),
                root.join("a/AGENTS.md"),
                nested.join("AGENTS.md"),
            ]
        );
    }

    #[tokio::test]
    async fn system_prompt_collects_global_and_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let home = base.join("home");
        let root = base.join("repo");
        let nested = root.join("a/b");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(home.join("AGENTS.md"), "global rule").unwrap();
        std::fs::write(root.join("AGENTS.md"), "root rule").unwrap();
        std::fs::write(nested.join("AGENTS.md"), "nested rule").unwrap();
        std::fs::write(base.join("AGENTS.md"), "outside rule").unwrap();
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &settings(&home.join("AGENTS.md"), 1000),
            &no_dirs(),
        )
        .unwrap();

        let text = prompts.system_prompt(&nested).await;
        let expected = render(
            SYSTEM,
            &nested,
            &[
                (home.join("AGENTS.md"), "global rule".into()),
                (root.join("AGENTS.md"), "root rule".into()),
                (nested.join("AGENTS.md"), "nested rule".into()),
            ],
            1000,
            &[],
            &empty_memory(root.to_str().unwrap()),
        );
        assert_eq!(text, expected);
        assert!(text.contains(&nested.display().to_string()));
        assert!(!text.contains("{workspace}"));
        assert!(!text.contains("outside rule"));
    }

    #[tokio::test]
    async fn system_prompt_without_git_checks_only_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let ws = base.join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(base.join("AGENTS.md"), "parent rule").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "ws rule").unwrap();
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &settings(&base.join("missing.md"), 1000),
            &no_dirs(),
        )
        .unwrap();

        let text = prompts.system_prompt(&ws).await;
        assert_eq!(
            text,
            render(
                SYSTEM,
                &ws,
                &[(ws.join("AGENTS.md"), "ws rule".into())],
                1000,
                &[],
                &empty_memory(ws.to_str().unwrap()),
            )
        );
    }

    #[tokio::test]
    async fn system_prompt_without_files_has_no_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let ws = canonical(dir.path());
        std::fs::create_dir_all(ws.join("sub/AGENTS.md")).unwrap();
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &settings(&ws.join("missing.md"), 1000),
            &no_dirs(),
        )
        .unwrap();
        let sub = ws.join("sub");
        let text = prompts.system_prompt(&sub).await;
        assert_eq!(
            text,
            format!(
                "{}\n\n{}",
                SYSTEM
                    .replace("{workspace}", &sub.display().to_string())
                    .trim_end(),
                memory_tail(sub.to_str().unwrap())
            )
        );
        assert!(!text.contains("# Instructions"));
        assert!(!text.contains("# Skills"));
    }

    #[tokio::test]
    async fn same_file_is_used_once() {
        let dir = tempfile::tempdir().unwrap();
        let ws = canonical(dir.path());
        std::fs::write(ws.join("AGENTS.md"), "only once").unwrap();
        std::os::unix::fs::symlink(ws.join("AGENTS.md"), ws.join("link.md")).unwrap();
        for global in [ws.join("AGENTS.md"), ws.join("link.md")] {
            let prompts = Prompts::new(
                &PromptsSettings::default(),
                &settings(&global, 1000),
                &no_dirs(),
            )
            .unwrap();
            let text = prompts.system_prompt(&ws).await;
            assert_eq!(text.matches("only once").count(), 1, "{text}");
            assert_eq!(instructions(&text).matches("## ").count(), 1, "{text}");
        }
    }

    #[tokio::test]
    async fn budget_applies_to_all_files_together() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let ws = base.join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(base.join("global.md"), "ggg").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "éééé").unwrap();
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &settings(&base.join("global.md"), 6),
            &no_dirs(),
        )
        .unwrap();
        let text = prompts.system_prompt(&ws).await;
        let expected = format!(
            "## {}\n\nggg\n\n## {}\n\né",
            base.join("global.md").display(),
            ws.join("AGENTS.md").display()
        );
        assert!(instructions(&text).ends_with(&expected), "{text}");
    }

    #[tokio::test]
    async fn system_prompt_lists_skills_and_notes() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let repo = base.join("repo");
        let ws = repo.join("sub");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        let dirs = dirs(&base);
        for (root, name, description) in [
            (base.join(".agents/skills"), "pdf", "home pdf"),
            (repo.join(".agents/skills"), "pdf", "repo pdf"),
            (ws.join(".agents/skills"), "git-release", "Release"),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("SKILL.md"),
                format!("---\ndescription: {description}\n---\n"),
            )
            .unwrap();
        }
        memory::write(
            &memory::dir(&dirs, Scope::Global, &ws),
            "style",
            "short answers",
            "x",
        )
        .await
        .unwrap();
        memory::write(
            &memory::dir(&dirs, Scope::Project, &repo),
            "db",
            "uses sqlite",
            "y",
        )
        .await
        .unwrap();
        let prompts = Prompts::new(
            &PromptsSettings::default(),
            &settings(&base.join("missing.md"), 1000),
            &dirs,
        )
        .unwrap();
        let text = prompts.system_prompt(&ws).await;
        let tail = format!(
            "# Skills\n\n{SKILLS_NOTE}\n\n- git-release: Release\n- pdf: repo pdf\n\n# Memory\n\n{MEMORY_NOTE}\n\n## Global\n\n- style: short answers\n\n## Project {}\n\n- db: uses sqlite\n",
            repo.display()
        );
        assert!(text.ends_with(&tail), "{text}");
    }

    #[tokio::test]
    async fn custom_system_prompt_gets_all_sections() {
        let dir = tempfile::tempdir().unwrap();
        let ws = canonical(dir.path());
        std::fs::write(ws.join("s.md"), "custom {workspace}").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "rule").unwrap();
        std::fs::create_dir_all(ws.join(".agents/skills/pdf")).unwrap();
        std::fs::write(
            ws.join(".agents/skills/pdf/SKILL.md"),
            "---\ndescription: Read PDFs\n---\n",
        )
        .unwrap();
        let prompts = Prompts::new(
            &PromptsSettings {
                system: Some(ws.join("s.md")),
                compaction: None,
            },
            &settings(&ws.join("missing.md"), 1000),
            &no_dirs(),
        )
        .unwrap();
        let text = prompts.system_prompt(&ws).await;
        assert!(text.starts_with(&format!("custom {}\n\n# Instructions", ws.display())));
        assert!(text.contains("\n\nrule\n\n# Skills\n\n"), "{text}");
        assert!(text.contains("- pdf: Read PDFs\n\n# Memory\n\n"), "{text}");
        assert!(text.ends_with(&memory_tail(ws.to_str().unwrap())), "{text}");
    }
}
