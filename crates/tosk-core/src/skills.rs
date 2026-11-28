use std::collections::{BTreeMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::Dirs;
use crate::prompts::project_dirs;

const SKILL_FILE: &str = "SKILL.md";

const SKILLS_DIR: &str = ".agents/skills";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FrontMatter {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// Lists the existing skill roots from lowest to highest priority, each once by canonical path.
///
/// - `dirs`: tosk and user home directories.
/// - `workspace`: session workspace path.
/// - returns: canonical root directories in priority order.
pub fn roots(dirs: &Dirs, workspace: &Path) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = dirs
        .user_home
        .iter()
        .map(|home| home.join(SKILLS_DIR))
        .collect();
    candidates.extend(
        project_dirs(workspace)
            .iter()
            .map(|dir| dir.join(SKILLS_DIR)),
    );
    let mut seen = HashSet::new();
    let mut roots: Vec<PathBuf> = candidates
        .iter()
        .rev()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .filter(|path| path.is_dir() && seen.insert(path.clone()))
        .collect();
    roots.reverse();
    roots
}

/// Finds the skills of a workspace, a higher-priority root winning on equal names.
///
/// - `dirs`: tosk and user home directories.
/// - `workspace`: session workspace path.
/// - returns: skills sorted by name.
pub async fn find(dirs: &Dirs, workspace: &Path) -> Vec<SkillInfo> {
    let mut skills = BTreeMap::new();
    for root in roots(dirs, workspace) {
        for skill in in_root(&root).await {
            skills.insert(skill.name.clone(), skill);
        }
    }
    skills.into_values().collect()
}

/// Splits a file into its YAML front matter and the text after it.
///
/// - `text`: file contents starting with a `---` line.
/// - returns: front matter with a one-line description and the rest, `None` without valid front matter.
pub fn split_front_matter(text: &str) -> Option<(FrontMatter, &str)> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let yaml = &rest[..offset];
            let mut front: FrontMatter = if yaml.trim().is_empty() {
                FrontMatter::default()
            } else {
                serde_yaml_ng::from_str(yaml).ok()?
            };
            front.description = front.description.as_deref().map(one_line);
            return Some((front, &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

/// Lists the files of a skill other than `SKILL.md`, skipping hidden files and directories.
///
/// - `skill`: skill to list.
/// - returns: relative paths sorted, or the io error.
pub async fn files(skill: &SkillInfo) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let mut entries = tokio::fs::read_dir(skill.dir.join(&rel)).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = rel.join(&name);
            let kind = entry.file_type().await?;
            if kind.is_dir() {
                pending.push(path);
            } else if path != Path::new(SKILL_FILE)
                && tokio::fs::metadata(entry.path())
                    .await
                    .is_ok_and(|meta| meta.is_file())
            {
                files.push(path.to_string_lossy().into_owned());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Reads a text file of a skill whose canonical path stays inside the skill directory.
///
/// - `skill`: skill that holds the file.
/// - `file`: path relative to the skill directory.
/// - returns: file text, `InvalidInput` for a path outside the skill or a file that is not text.
pub async fn read_file(skill: &SkillInfo, file: &str) -> io::Result<String> {
    let dir = tokio::fs::canonicalize(&skill.dir).await?;
    let path = tokio::fs::canonicalize(dir.join(file)).await?;
    if !path.starts_with(&dir) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path escapes skill directory",
        ));
    }
    let bytes = tokio::fs::read(&path).await?;
    String::from_utf8(bytes).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "not a text file"))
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

/// Reads the skills of one root from its direct subdirectories with `SKILL.md`.
///
/// - `root`: canonical skill root.
/// - returns: valid skills sorted by directory name.
async fn in_root(root: &Path) -> Vec<SkillInfo> {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        dirs.push(entry.path());
    }
    dirs.sort();
    let mut skills = Vec::new();
    for dir in dirs {
        let Ok(text) = tokio::fs::read_to_string(dir.join(SKILL_FILE)).await else {
            continue;
        };
        let Some((front, _)) = split_front_matter(&text) else {
            continue;
        };
        let Some(description) = front.description.filter(|d| !d.is_empty()) else {
            continue;
        };
        let Ok(dir) = tokio::fs::canonicalize(&dir).await else {
            continue;
        };
        let name = front
            .name
            .map(|name| one_line(&name))
            .filter(|name| !name.is_empty())
            .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()));
        let Some(name) = name else {
            continue;
        };
        skills.push(SkillInfo {
            name,
            description,
            dir,
        });
    }
    skills
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    fn dirs(home: Option<&Path>) -> Dirs {
        Dirs {
            tosk_home: PathBuf::from("/unused"),
            user_home: home.map(Path::to_path_buf),
        }
    }

    fn skill(root: &Path, dir: &str, text: &str) -> PathBuf {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(SKILL_FILE), text).unwrap();
        path
    }

    fn info(name: &str, description: &str, dir: &Path) -> SkillInfo {
        SkillInfo {
            name: name.into(),
            description: description.into(),
            dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn split_front_matter_reads_known_keys_and_body() {
        let (front, body) =
            split_front_matter("---\nname: pdf\ndescription: \"a: b\"\nother: 1\n---\nbody\n")
                .unwrap();
        assert_eq!(
            front,
            FrontMatter {
                name: Some("pdf".into()),
                description: Some("a: b".into()),
            }
        );
        assert_eq!(body, "body\n");
    }

    #[test]
    fn split_front_matter_flattens_description() {
        let (front, body) =
            split_front_matter("---\r\ndescription: >\r\n  one\r\n  two\r\n---\r\n").unwrap();
        assert_eq!(front.description.as_deref(), Some("one two"));
        assert_eq!(body, "");
    }

    #[test]
    fn split_front_matter_accepts_empty_block() {
        let (front, body) = split_front_matter("---\n---\ntext").unwrap();
        assert_eq!(front, FrontMatter::default());
        assert_eq!(body, "text");
    }

    #[test]
    fn split_front_matter_rejects_bad_input() {
        for text in [
            "no front matter",
            "---\nname: x\n",
            "---\ndescription: [x\n---\n",
            "---\n- a\n- b\n---\n",
            " ---\ndescription: x\n---\n",
        ] {
            assert!(split_front_matter(text).is_none(), "{text}");
        }
    }

    #[test]
    fn one_line_replaces_breaks_and_trims() {
        assert_eq!(one_line(" a\nb\r\nc\rd \n"), "a b c d");
    }

    #[test]
    fn roots_go_from_user_home_to_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let base = canonical(tmp.path());
        let home = base.join("home");
        let repo = base.join("repo");
        let ws = repo.join("a/b");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        for dir in [&home, &repo, &repo.join("a"), &ws, &base] {
            std::fs::create_dir_all(dir.join(SKILLS_DIR)).unwrap();
        }
        assert_eq!(
            roots(&dirs(Some(&home)), &ws),
            vec![
                home.join(SKILLS_DIR),
                repo.join(SKILLS_DIR),
                repo.join("a").join(SKILLS_DIR),
                ws.join(SKILLS_DIR),
            ]
        );
        assert_eq!(roots(&dirs(None), &ws).len(), 3);
    }

    #[test]
    fn roots_without_git_use_only_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let base = canonical(tmp.path());
        let ws = base.join("ws");
        std::fs::create_dir_all(base.join(SKILLS_DIR)).unwrap();
        std::fs::create_dir_all(ws.join(SKILLS_DIR)).unwrap();
        assert_eq!(roots(&dirs(None), &ws), vec![ws.join(SKILLS_DIR)]);
    }

    #[test]
    fn roots_skip_missing_and_repeat_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = canonical(tmp.path());
        let ws = home.join("ws");
        std::fs::create_dir_all(home.join(SKILLS_DIR)).unwrap();
        std::fs::create_dir_all(ws.join(".agents")).unwrap();
        std::fs::create_dir(home.join(".git")).unwrap();
        assert_eq!(roots(&dirs(Some(&home)), &ws), vec![home.join(SKILLS_DIR)]);
        std::os::unix::fs::symlink(home.join(SKILLS_DIR), ws.join(SKILLS_DIR)).unwrap();
        assert_eq!(roots(&dirs(Some(&home)), &ws), vec![home.join(SKILLS_DIR)]);
    }

    #[test]
    fn home_as_project_root_counts_in_project_order() {
        let tmp = tempfile::tempdir().unwrap();
        let home = canonical(tmp.path());
        let ws = home.join("ws");
        std::fs::create_dir(home.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(SKILLS_DIR)).unwrap();
        std::fs::create_dir_all(ws.join(SKILLS_DIR)).unwrap();
        assert_eq!(
            roots(&dirs(Some(&home)), &ws),
            vec![home.join(SKILLS_DIR), ws.join(SKILLS_DIR)]
        );
    }

    #[tokio::test]
    async fn find_reads_direct_subdirs_with_valid_skill_file() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = canonical(tmp.path());
        let root = ws.join(SKILLS_DIR);
        let pdf = skill(&root, "pdf", "---\ndescription: Read PDFs\n---\n\nbody");
        let named = skill(
            &root,
            "dir-name",
            "---\nname: git-release\ndescription: Release\n---\n",
        );
        skill(&root, "no-desc", "---\nname: x\n---\n");
        skill(&root, "empty-desc", "---\ndescription: \"\"\n---\n");
        skill(&root, "broken", "---\ndescription: [x\n---\n");
        skill(&root, "plain", "just text");
        skill(&root, "outer/deep", "---\ndescription: too deep\n---\n");
        std::fs::write(root.join("SKILL.md"), "---\ndescription: root\n---\n").unwrap();
        assert_eq!(
            find(&dirs(None), &ws).await,
            vec![
                info("git-release", "Release", &named),
                info("pdf", "Read PDFs", &pdf),
            ]
        );
    }

    #[tokio::test]
    async fn find_prefers_higher_priority_root() {
        let tmp = tempfile::tempdir().unwrap();
        let base = canonical(tmp.path());
        let home = base.join("home");
        let ws = base.join("ws");
        skill(
            &home.join(SKILLS_DIR),
            "pdf",
            "---\ndescription: home\n---\n",
        );
        let only_home = skill(&home.join(SKILLS_DIR), "solo", "---\ndescription: s\n---\n");
        let local = skill(
            &ws.join(SKILLS_DIR),
            "other",
            "---\nname: pdf\ndescription: local\n---\n",
        );
        assert_eq!(
            find(&dirs(Some(&home)), &ws).await,
            vec![info("pdf", "local", &local), info("solo", "s", &only_home)]
        );
    }

    #[tokio::test]
    async fn find_without_roots_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(find(&dirs(None), tmp.path()).await.is_empty());
    }

    #[tokio::test]
    async fn files_lists_other_files_sorted_without_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = skill(&canonical(tmp.path()), "s", "---\ndescription: d\n---\n");
        for file in [
            "b.md",
            "a/z.sh",
            "a/b/c.txt",
            ".hidden",
            ".git/config",
            "a/.secret",
            "sub/SKILL.md",
        ] {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let skill = info("s", "d", &dir);
        assert_eq!(
            files(&skill).await.unwrap(),
            vec!["a/b/c.txt", "a/z.sh", "b.md", "sub/SKILL.md"]
        );
    }

    #[tokio::test]
    async fn read_file_reads_inside_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = skill(&canonical(tmp.path()), "s", "---\ndescription: d\n---\n");
        std::fs::create_dir(dir.join("ref")).unwrap();
        std::fs::write(dir.join("ref/guide.md"), "guide").unwrap();
        let skill = info("s", "d", &dir);
        assert_eq!(read_file(&skill, "ref/guide.md").await.unwrap(), "guide");
        assert_eq!(
            read_file(&skill, "./ref/../ref/guide.md").await.unwrap(),
            "guide"
        );
    }

    #[tokio::test]
    async fn read_file_rejects_paths_outside_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let base = canonical(tmp.path());
        let dir = skill(&base, "s", "---\ndescription: d\n---\n");
        std::fs::write(base.join("secret.txt"), "s").unwrap();
        std::os::unix::fs::symlink(base.join("secret.txt"), dir.join("link")).unwrap();
        let skill = info("s", "d", &dir);
        let outside = base.join("secret.txt");
        for file in ["../secret.txt", "link", outside.to_str().unwrap()] {
            let err = read_file(&skill, file).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{file}");
        }
    }

    #[tokio::test]
    async fn read_file_rejects_binary_and_reports_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = skill(&canonical(tmp.path()), "s", "---\ndescription: d\n---\n");
        std::fs::write(dir.join("bin"), [0xff, 0xfe, 0x00]).unwrap();
        let skill = info("s", "d", &dir);
        let err = read_file(&skill, "bin").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "not a text file");
        let err = read_file(&skill, "missing").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
