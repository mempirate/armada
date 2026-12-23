//! What git says about a workspace, asked of the `git` command. Everything here blocks, so it
//! runs off the main loop.

use std::path::Path;
use std::process::{Command, Stdio};

use armada_proto::{FileChange, LineChanges, MAX_LISTED_CHANGES, Unstaged};

/// `git` in `workspace`, whatever repository armadad itself was started in. It takes no locks
/// just to look, which could get in the way of an agent's own git commands.
fn git(workspace: &Path) -> Command {
    let mut git = Command::new("git");
    git.arg("-C").arg(workspace).stdin(Stdio::null());
    git.env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(name);
    }
    git
}

/// What `command` prints, or what it says went wrong.
fn run(command: &mut Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|err| format!("Could not run git: {err}"))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    if output.status.success() {
        Ok(text(&output.stdout))
    } else {
        Err(text(&output.stderr).trim().to_owned())
    }
}

/// The files `git diff --numstat -z` lists. Binary files have no lines.
fn numstat(listed: &str) -> impl Iterator<Item = FileChange> + '_ {
    listed.split_terminator('\0').filter_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let (added, removed) = (fields.next()?, fields.next()?);
        Some(FileChange {
            path: fields.next()?.to_owned(),
            lines: LineChanges {
                added: added.parse().unwrap_or(0),
                removed: removed.parse().unwrap_or(0),
            },
            new: false,
        })
    })
}

/// The changes in `workspace`'s repository that aren't staged: `None` without any, or outside
/// a repository. New files count as files, but have no lines, as in `git diff`.
pub(crate) fn unstaged(workspace: &Path) -> Option<Unstaged> {
    let diff = ["diff", "--numstat", "--no-renames", "--no-ext-diff", "-z"];
    let changed = run(git(workspace).args(diff)).ok()?;
    let new = [
        "ls-files",
        "-o",
        "--exclude-standard",
        "--full-name",
        "-z",
        "--",
        ":/",
    ];
    let new = run(git(workspace).args(new)).unwrap_or_default();
    let new = new.split_terminator('\0').map(|path| FileChange {
        path: path.to_owned(),
        lines: LineChanges::default(),
        new: true,
    });
    let mut unstaged = Unstaged::default();
    for file in numstat(&changed).chain(new) {
        unstaged.lines += file.lines;
        unstaged.count += 1;
        if unstaged.files.len() < MAX_LISTED_CHANGES {
            unstaged.files.push(file);
        }
    }
    (unstaged.count > 0).then_some(unstaged)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A repository with one commit of `f` ("a", "b", "c"), deleted when dropped.
    pub(crate) struct Repo(pub(crate) PathBuf);

    impl Repo {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("armada-git-{}", armada_proto::new_id()));
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let repo = Self(dir.canonicalize().unwrap());
            repo.git(&["init", "-q", "-b", "main"]);
            repo.write("f", "a\nb\nc\n");
            repo.write(".gitignore", "*.log\n");
            repo.commit();
            repo
        }

        pub(crate) fn git(&self, args: &[&str]) -> String {
            let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            run(git(&self.0).args(me).args(args)).unwrap()
        }

        pub(crate) fn write(&self, name: &str, text: &str) {
            std::fs::write(self.0.join(name), text).unwrap();
        }

        pub(crate) fn commit(&self) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--no-gpg-sign", "-m", "commit"]);
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unstaged_changes_are_counted_by_file() {
        let repo = Repo::new();
        assert_eq!(unstaged(&repo.0), None);
        repo.write("f", "a\nB\nc\nd\n");
        repo.write("sub/né w", "x\n");
        repo.write("noise.log", "x\n");
        repo.write("staged", "x\n");
        repo.git(&["add", "staged"]);
        let lines = LineChanges {
            added: 2,
            removed: 1,
        };
        let found = unstaged(&repo.0).unwrap();
        assert_eq!((found.count, found.lines), (2, lines));
        let files: Vec<_> = found.files.iter().map(|f| (&*f.path, f.new)).collect();
        assert_eq!(files, [("f", false), ("sub/né w", true)]);
        // The same from a folder in it.
        assert_eq!(unstaged(&repo.0.join("sub")), Some(found));
        assert_eq!(unstaged(Path::new("/")), None);
    }
}
