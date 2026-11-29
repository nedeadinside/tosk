use std::path::Path;

use frizbee::{Config, Matcher};
use ignore::WalkBuilder;

pub const MAX_FILES: usize = 50_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub path: String,
    pub indices: Vec<usize>,
}

/// Lists workspace files and directories.
///
/// - `workspace`: workspace root.
/// - returns: sorted relative paths.
pub fn list(workspace: &Path) -> Vec<String> {
    list_with_limit(workspace, MAX_FILES)
}

/// Lists workspace entries up to a limit.
///
/// - `workspace`: workspace root.
/// - `limit`: maximum number of entries.
/// - returns: sorted relative paths.
fn list_with_limit(workspace: &Path, limit: usize) -> Vec<String> {
    let mut paths: Vec<String> = WalkBuilder::new(workspace)
        .hidden(true)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() > 0)
        .take(limit)
        .filter_map(|entry| {
            let rel = entry.path().strip_prefix(workspace).ok()?;
            let mut path = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                path.push('/');
            }
            Some(path)
        })
        .collect();
    paths.sort();
    paths
}

/// Ranks paths against a fuzzy query.
///
/// - `query`: search text.
/// - `paths`: candidate paths.
/// - `limit`: maximum number of results.
/// - returns: best matches with matched char indices.
pub fn best(query: &str, paths: &[String], limit: usize) -> Vec<Match> {
    if query.is_empty() {
        return paths
            .iter()
            .take(limit)
            .map(|path| Match {
                path: path.clone(),
                indices: Vec::new(),
            })
            .collect();
    }
    rank(query, paths)
        .into_iter()
        .take(limit)
        .map(|(i, indices)| Match {
            path: paths[i].clone(),
            indices,
        })
        .collect()
}

/// Ranks texts against a fuzzy query.
///
/// - `query`: search text.
/// - `texts`: candidate texts.
/// - returns: matching text indices with matched char indices.
pub fn rank(query: &str, texts: &[String]) -> Vec<(usize, Vec<usize>)> {
    let config = Config::default().max_typos(Some(0));
    let mut matcher = Matcher::new(query, &config);
    let mut found = matcher.match_list_indices(texts);
    found.sort_by(|a, b| b.score.cmp(&a.score).then(a.index.cmp(&b.index)));
    found
        .into_iter()
        .map(|m| {
            let i = m.index as usize;
            (i, char_indices(&texts[i], &m.indices))
        })
        .collect()
}

/// Converts matched byte offsets to ascending char indices.
///
/// - `path`: matched path.
/// - `offsets`: matched byte offsets.
/// - returns: char indices.
fn char_indices(path: &str, offsets: &[u32]) -> Vec<usize> {
    path.char_indices()
        .enumerate()
        .filter(|(_, (start, c))| {
            let end = start + c.len_utf8();
            offsets
                .iter()
                .any(|&o| (*start..end).contains(&(o as usize)))
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lists_files_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "").unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/b.rs"), "").unwrap();
        assert_eq!(list(dir.path()), vec!["a.rs", "src/", "src/b.rs"]);
    }

    #[test]
    fn respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        fs::create_dir(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("target/x"), "").unwrap();
        fs::write(dir.path().join("a.rs"), "").unwrap();
        let paths = list(dir.path());
        assert!(paths.iter().all(|p| !p.starts_with("target")));
        assert!(paths.contains(&"a.rs".to_string()));
    }

    #[test]
    fn skips_hidden() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "").unwrap();
        fs::write(dir.path().join("a.rs"), "").unwrap();
        assert_eq!(list(dir.path()), vec!["a.rs"]);
    }

    #[test]
    fn caps_entries() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "d", "e"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        assert_eq!(list_with_limit(dir.path(), 3).len(), 3);
    }

    #[test]
    fn best_ranks_and_limits() {
        let paths = vec![
            "a/s_e_s_s.rs".to_string(),
            "Cargo.toml".to_string(),
            "src/session.rs".to_string(),
        ];
        let found = best("sess", &paths, 10);
        assert_eq!(found[0].path, "src/session.rs");
        assert_eq!(found[0].indices, vec![4, 5, 6, 7]);
        assert!(found.iter().all(|m| m.path != "Cargo.toml"));
        assert_eq!(best("sess", &paths, 1).len(), 1);
    }

    #[test]
    fn best_non_ascii_char_indices() {
        let paths = vec!["docs/дока.md".to_string()];
        let found = best("дока", &paths, 5);
        assert_eq!(found[0].indices, vec![5, 6, 7, 8]);
    }

    #[test]
    fn best_empty_query() {
        let paths = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let found = best("", &paths, 2);
        let got: Vec<&str> = found.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(got, vec!["a", "b"]);
        assert!(found.iter().all(|m| m.indices.is_empty()));
    }
}
