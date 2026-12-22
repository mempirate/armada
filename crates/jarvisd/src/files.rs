//! Finds a workspace's files, for the `@` references clients complete.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use ignore::WalkBuilder;
use jarvis_proto::MAX_FOUND_FILES;
use jarvis_proto::fuzzy::{match_path, query_chars};

/// The most files listed in one workspace: about 10 MB of paths.
const MAX_LISTED: usize = 100_000;

/// The files and folders of one workspace, as last listed.
#[derive(Default)]
pub(crate) struct FileIndex(Mutex<Option<Vec<String>>>);

impl FileIndex {
    /// The files and folders of `workspace` that best match `query`, best first. They are
    /// listed anew for an empty query, which is how a search starts.
    pub(crate) fn search(&self, workspace: &Path, query: &str) -> Vec<String> {
        let mut listed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if query.is_empty() || listed.is_none() {
            *listed = Some(with_folders(list(workspace)));
        }
        best(listed.as_deref().unwrap_or_default(), query)
    }
}

fn best(paths: &[String], query: &str) -> Vec<String> {
    let query = query_chars(query);
    let mut found: Vec<(i32, &String)> = paths
        .iter()
        .filter_map(|path| Some((match_path(path, &query)?.score, path)))
        .collect();
    // Stable: equal scores keep the listing's order.
    found.sort_by_key(|(score, _)| Reverse(*score));
    found.truncate(MAX_FOUND_FILES);
    found.into_iter().map(|(_, path)| path.clone()).collect()
}

/// `files` and the folders they are in, those nearest the top first.
fn with_folders(files: Vec<String>) -> Vec<String> {
    let mut folders = BTreeSet::new();
    for file in &files {
        for (at, _) in file.match_indices('/') {
            folders.insert(&file[..=at]);
        }
    }
    let mut paths: Vec<String> = folders.into_iter().map(str::to_owned).collect();
    paths.extend(files);
    paths.sort_by_cached_key(|path| {
        let depth = path.trim_end_matches('/').matches('/').count();
        (depth, path.to_lowercase())
    });
    paths
}

/// The files in `workspace`, relative to it, without what its `.gitignore`s (and Git's own
/// excludes) ignore, whether or not it's a Git repository. Only paths are read, up to
/// [`MAX_LISTED`].
fn list(workspace: &Path) -> Vec<String> {
    WalkBuilder::new(workspace)
        // Dotfiles like `.github/` count; `.gitignore` applies outside Git too.
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| !matches!(entry.file_name().to_str(), Some(".git" | "node_modules")))
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| !kind.is_dir()))
        .filter_map(|entry| {
            Some(
                entry
                    .path()
                    .strip_prefix(workspace)
                    .ok()?
                    .to_str()?
                    .to_owned(),
            )
        })
        .take(MAX_LISTED)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
    }

    #[test]
    fn a_search_finds_what_the_workspace_has_now_and_doesnt_ignore() {
        let root = std::env::temp_dir().join(format!("jarvisd-files-{}", jarvis_proto::new_id()));
        write(
            &root,
            &[
                "src/main.rs",
                "src/old.rs",
                "README.md",
                "out/a.o",
                "src/gen/x.rs",
                "node_modules/a/index.js",
                ".git/config",
            ],
        );
        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        std::fs::write(root.join("src/.gitignore"), "gen\n").unwrap();
        let index = FileIndex::default();
        assert_eq!(
            index.search(&root, ""),
            [
                ".gitignore",
                "README.md",
                "src/",
                "src/.gitignore",
                "src/main.rs",
                "src/old.rs"
            ]
        );

        // A new search lists the files again; typing on filters that list.
        std::fs::remove_file(root.join("src/old.rs")).unwrap();
        write(&root, &["docs/my notes.md"]);
        assert_eq!(index.search(&root, "old"), ["src/old.rs"]);
        assert!(index.search(&root, "").contains(&"docs/my notes.md".into()));
        assert_eq!(index.search(&root, "old"), [""; 0]);
        assert_eq!(index.search(&root, "src/m"), ["src/main.rs"]);

        // A folder within a workspace follows the ignore files above it.
        write(&root, &["src/out/b.o"]);
        let inner = FileIndex::default();
        assert_eq!(
            inner.search(&root.join("src"), ""),
            [".gitignore", "main.rs"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
