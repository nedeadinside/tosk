use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Dirs;
use crate::prompts::project_root;

const MAX_NAME: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub scope: Scope,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub project_root: PathBuf,
    pub global: Vec<Note>,
    pub project: Vec<Note>,
}

#[derive(Serialize)]
struct Header<'a> {
    name: &'a str,
    description: &'a str,
}

#[derive(Deserialize)]
struct Parsed {
    description: Option<String>,
}

/// Returns the notes directory of a scope for a workspace.
///
/// - `dirs`: tosk and user home directories.
/// - `scope`: note scope.
/// - `workspace`: session workspace path.
/// - returns: directory that holds the notes of the scope.
pub fn dir(dirs: &Dirs, scope: Scope, workspace: &Path) -> PathBuf {
    match scope {
        Scope::Global => dirs.tosk_home.join("memory"),
        Scope::Project => dirs
            .tosk_home
            .join("projects")
            .join(project_key(&canonical_root(workspace)))
            .join("memory"),
    }
}

/// Turns a project root path into a directory name.
///
/// - `root`: project root path.
/// - returns: the path with every `/` replaced by `-`.
pub fn project_key(root: &Path) -> String {
    root.to_string_lossy().replace('/', "-")
}

/// Checks that a note name is 1 to 64 characters from `a-z`, `0-9` and `-`.
///
/// - `name`: note name.
/// - returns: whether the name is valid.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Lists the readable notes of a directory sorted by name.
///
/// - `dir`: notes directory.
/// - `scope`: scope to put on the notes.
/// - returns: notes, empty when the directory is missing.
pub async fn list(dir: &Path, scope: Scope) -> Vec<Note> {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !valid_name(name) {
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Some((description, _)) = parse(&text) else {
            continue;
        };
        notes.push(Note {
            scope,
            name: name.to_string(),
            description,
        });
    }
    notes.sort_by(|a, b| a.name.cmp(&b.name));
    notes
}

/// Lists the global and project notes of a workspace.
///
/// - `dirs`: tosk and user home directories.
/// - `workspace`: session workspace path.
/// - returns: project root and the notes of both scopes.
pub async fn snapshot(dirs: &Dirs, workspace: &Path) -> MemorySnapshot {
    MemorySnapshot {
        project_root: canonical_root(workspace),
        global: list(&dir(dirs, Scope::Global, workspace), Scope::Global).await,
        project: list(&dir(dirs, Scope::Project, workspace), Scope::Project).await,
    }
}

/// Saves a note through a temp file renamed over `<name>.md`.
///
/// - `dir`: notes directory, created if missing.
/// - `name`: note name.
/// - `description`: one-line note description.
/// - `content`: note text.
/// - returns: `()` or the io error, `InvalidInput` for a bad name.
pub async fn write(dir: &Path, name: &str, description: &str, content: &str) -> io::Result<()> {
    let path = note_path(dir, name)?;
    let description = one_line(description);
    let header = serde_yaml_ng::to_string(&Header {
        name,
        description: &description,
    })
    .map_err(io::Error::other)?;
    let text = format!("---\n{header}---\n\n{content}");
    tokio::fs::create_dir_all(dir).await?;
    let temp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    if let Err(e) = tokio::fs::write(&temp, text).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&temp, &path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e);
    }
    Ok(())
}

/// Reads a note.
///
/// - `dir`: notes directory.
/// - `name`: note name.
/// - returns: description and text, `None` when missing, `InvalidInput` for a bad name.
pub async fn read(dir: &Path, name: &str) -> io::Result<Option<(String, String)>> {
    let path = note_path(dir, name)?;
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (description, body) = parse(&text)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "bad note front matter"))?;
    let content = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body)
        .to_string();
    Ok(Some((description, content)))
}

/// Deletes a note.
///
/// - `dir`: notes directory.
/// - `name`: note name.
/// - returns: whether a note was removed, `InvalidInput` for a bad name.
pub async fn delete(dir: &Path, name: &str) -> io::Result<bool> {
    let path = note_path(dir, name)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Finds the project root of a workspace and resolves it to a canonical path.
///
/// - `workspace`: session workspace path.
/// - returns: canonical project root, or the plain one when it cannot be resolved.
fn canonical_root(workspace: &Path) -> PathBuf {
    let root = project_root(workspace);
    std::fs::canonicalize(&root).unwrap_or(root)
}

/// Builds the file path of a note after checking its name.
///
/// - `dir`: notes directory.
/// - `name`: note name.
/// - returns: `<dir>/<name>.md` or `InvalidInput` for a bad name.
fn note_path(dir: &Path, name: &str) -> io::Result<PathBuf> {
    if !valid_name(name) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid note name {name:?}"),
        ));
    }
    Ok(dir.join(format!("{name}.md")))
}

/// Splits a note file into its front matter description and the text after it.
///
/// - `text`: note file contents.
/// - returns: description and the rest of the file, `None` without valid front matter.
fn parse(text: &str) -> Option<(String, &str)> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let parsed: Parsed = serde_yaml_ng::from_str(&rest[..offset]).ok()?;
            return Some((one_line(&parsed.description?), &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

/// Replaces line breaks with spaces and trims the result.
///
/// - `text`: text that may span several lines.
/// - returns: the text on one line.
pub(crate) fn one_line(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(home: &Path) -> Dirs {
        Dirs {
            tosk_home: home.to_path_buf(),
            user_home: None,
        }
    }

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn global_dir_is_under_tosk_home() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        assert_eq!(
            dir(&dirs(home.path()), Scope::Global, ws.path()),
            home.path().join("memory")
        );
    }

    #[test]
    fn project_dir_uses_nearest_git_ancestor() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        let ws = repo.path().join("a/b");
        std::fs::create_dir_all(&ws).unwrap();
        let key = project_key(&canonical(repo.path()));
        assert_eq!(
            dir(&dirs(home.path()), Scope::Project, &ws),
            home.path().join("projects").join(key).join("memory")
        );
    }

    #[test]
    fn project_dir_falls_back_to_workspace() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let key = project_key(&canonical(ws.path()));
        assert_eq!(
            dir(&dirs(home.path()), Scope::Project, ws.path()),
            home.path().join("projects").join(key).join("memory")
        );
    }

    #[test]
    fn project_key_replaces_slashes() {
        assert_eq!(
            project_key(Path::new("/home/user/project")),
            "-home-user-project"
        );
    }

    #[test]
    fn valid_name_accepts_allowed_characters() {
        assert!(valid_name("a"));
        assert!(valid_name("code-comments-2"));
        assert!(valid_name(&"a".repeat(64)));
    }

    #[test]
    fn valid_name_rejects_others() {
        for name in [
            "",
            &"a".repeat(65),
            "Code",
            "a/b",
            "..",
            "a_b",
            "a.b",
            "a b",
        ] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn scope_serializes_snake_case() {
        assert_eq!(serde_json::to_string(&Scope::Global).unwrap(), "\"global\"");
        assert_eq!(
            serde_json::from_str::<Scope>("\"project\"").unwrap(),
            Scope::Project
        );
    }

    #[tokio::test]
    async fn write_then_read_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("x/memory");
        write(&dir, "note", "a fact", "line one\nline two\n")
            .await
            .unwrap();
        assert_eq!(
            read(&dir, "note").await.unwrap(),
            Some(("a fact".to_string(), "line one\nline two\n".to_string()))
        );
        let file = std::fs::read_to_string(dir.join("note.md")).unwrap();
        assert_eq!(
            file,
            "---\nname: note\ndescription: a fact\n---\n\nline one\nline two\n"
        );
    }

    #[tokio::test]
    async fn write_replaces_existing_note() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "note", "old", "old text").await.unwrap();
        write(tmp.path(), "note", "new", "new text").await.unwrap();
        assert_eq!(
            read(tmp.path(), "note").await.unwrap(),
            Some(("new".to_string(), "new text".to_string()))
        );
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["note.md"]);
    }

    #[tokio::test]
    async fn write_flattens_description_line_breaks() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "note", "one\ntwo\r\nthree\rfour", "text")
            .await
            .unwrap();
        let (description, _) = read(tmp.path(), "note").await.unwrap().unwrap();
        assert_eq!(description, "one two three four");
    }

    #[tokio::test]
    async fn hand_written_multiline_description_is_one_line() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("folded.md"),
            "---\r\ndescription: |\r\n  first\r\n  second\r\n---\r\n\r\ntext",
        )
        .unwrap();
        let notes = list(tmp.path(), Scope::Global).await;
        assert_eq!(notes[0].description, "first second");
        let (description, content) = read(tmp.path(), "folded").await.unwrap().unwrap();
        assert_eq!(description, "first second");
        assert_eq!(content, "text");
    }

    #[tokio::test]
    async fn description_with_yaml_syntax_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let description = "key: value, \"quoted\" and 'single' # not a comment";
        write(tmp.path(), "note", description, "text")
            .await
            .unwrap();
        let (read_back, _) = read(tmp.path(), "note").await.unwrap().unwrap();
        assert_eq!(read_back, description);
        let notes = list(tmp.path(), Scope::Global).await;
        assert_eq!(notes[0].description, description);
    }

    #[tokio::test]
    async fn bad_name_is_invalid_input() {
        let tmp = tempfile::tempdir().unwrap();
        let err = write(tmp.path(), "../x", "d", "c").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let err = read(tmp.path(), "A").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let err = delete(tmp.path(), "").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn list_is_sorted_and_skips_bad_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "beta", "second", "b").await.unwrap();
        write(dir, "alpha", "first", "a").await.unwrap();
        std::fs::write(dir.join("Bad_Name.md"), "---\ndescription: x\n---\n").unwrap();
        std::fs::write(dir.join("plain.md"), "no front matter").unwrap();
        std::fs::write(dir.join("nodesc.md"), "---\nname: nodesc\n---\n\ntext").unwrap();
        std::fs::write(dir.join("broken.md"), "---\ndescription: [x\n---\n").unwrap();
        std::fs::write(dir.join("other.txt"), "---\ndescription: x\n---\n").unwrap();
        std::fs::write(
            dir.join("stem.md"),
            "---\nname: something-else\ndescription: by stem\n---\n\ntext",
        )
        .unwrap();
        let notes = list(dir, Scope::Project).await;
        assert_eq!(
            notes,
            vec![
                Note {
                    scope: Scope::Project,
                    name: "alpha".to_string(),
                    description: "first".to_string(),
                },
                Note {
                    scope: Scope::Project,
                    name: "beta".to_string(),
                    description: "second".to_string(),
                },
                Note {
                    scope: Scope::Project,
                    name: "stem".to_string(),
                    description: "by stem".to_string(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn list_of_missing_dir_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            list(&tmp.path().join("none"), Scope::Global)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_reports_whether_note_existed() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "note", "d", "c").await.unwrap();
        assert!(delete(tmp.path(), "note").await.unwrap());
        assert!(!delete(tmp.path(), "note").await.unwrap());
        assert!(!tmp.path().join("note.md").exists());
    }

    #[tokio::test]
    async fn read_missing_note_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read(tmp.path(), "none").await.unwrap(), None);
        assert_eq!(read(&tmp.path().join("none"), "none").await.unwrap(), None);
    }

    #[tokio::test]
    async fn snapshot_lists_both_scopes() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        let ws = repo.path().join("sub");
        std::fs::create_dir(&ws).unwrap();
        let dirs = dirs(home.path());
        write(&dir(&dirs, Scope::Global, &ws), "g", "global note", "x")
            .await
            .unwrap();
        write(
            &dir(&dirs, Scope::Project, repo.path()),
            "p",
            "project note",
            "y",
        )
        .await
        .unwrap();
        let snap = snapshot(&dirs, &ws).await;
        assert_eq!(snap.project_root, canonical(repo.path()));
        assert_eq!(
            snap.global,
            vec![Note {
                scope: Scope::Global,
                name: "g".to_string(),
                description: "global note".to_string(),
            }]
        );
        assert_eq!(
            snap.project,
            vec![Note {
                scope: Scope::Project,
                name: "p".to_string(),
                description: "project note".to_string(),
            }]
        );
    }
}
