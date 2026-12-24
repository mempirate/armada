//! What git says about a workspace, asked of the `git` command. Everything here blocks, so it
//! runs off the main loop.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use armada_proto::{
    Branch, BranchUpstream, FileChange, LineChanges, MAX_LISTED_CHANGES, TurnChanges, Unstaged,
};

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

/// How long a background fetch after switching branches may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);

/// How long an explicit `git pull` may take.
const PULL_TIMEOUT: Duration = Duration::from_secs(60);

/// Like [`run`], for network git commands: disables interactive prompts/editors and bounds runtime.
fn run_bounded(command: &mut Command, timeout: Duration) -> Result<String, String> {
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| format!("Could not run git: {err}"))?;
    fn drain_pipe<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    }
    let out = drain_pipe(child.stdout.take());
    let err = drain_pipe(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("git timed out waiting for the remote".to_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => return Err(format!("Could not wait for git: {err}")),
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if status.success() {
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    } else {
        let msg = String::from_utf8_lossy(&stderr).trim().to_owned();
        Err(if msg.is_empty() {
            "git failed".to_owned()
        } else {
            msg
        })
    }
}

fn parse_upstream(upstream: &str, track: &str) -> Option<BranchUpstream> {
    if upstream.is_empty() {
        return None;
    }
    let mut ahead = 0;
    let mut behind = 0;
    let mut gone = false;
    for part in track.split(',') {
        let part = part.trim();
        if part == "gone" {
            gone = true;
        } else if let Some(n) = part.strip_prefix("ahead ") {
            ahead = n.parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            behind = n.parse().unwrap_or(0);
        }
    }
    Some(BranchUpstream {
        name: upstream.to_owned(),
        ahead,
        behind,
        gone,
    })
}

/// The local branches of `workspace`'s repository, the latest commit's first.
pub(crate) fn branches(workspace: &Path) -> Result<Vec<Branch>, String> {
    let format =
        "--format=%(refname:short)%00%(worktreepath)%00%(upstream:short)%00%(upstream:track,nobracket)";
    let list = [
        "for-each-ref",
        "--sort=-committerdate",
        format,
        "refs/heads",
    ];
    let listed = run(git(workspace).args(list))?;
    let branch = |line: &str| {
        let mut fields = line.splitn(4, '\0');
        let name = fields.next()?;
        let checkout = fields.next()?;
        let upstream = fields.next().unwrap_or("");
        let track = fields.next().unwrap_or("");
        Some(Branch {
            name: name.to_owned(),
            checkout: Some(checkout.to_owned()).filter(|path| !path.is_empty()),
            upstream: parse_upstream(upstream, track),
        })
    };
    Ok(listed.lines().filter_map(branch).collect())
}

fn branch_upstream(workspace: &Path, branch: &str) -> Option<BranchUpstream> {
    let format = "--format=%(upstream:short)%00%(upstream:track,nobracket)";
    let target = format!("refs/heads/{branch}");
    let out = run(git(workspace).args(["for-each-ref", format, &target])).ok()?;
    let line = out.lines().next()?;
    let (upstream, track) = line.split_once('\0')?;
    parse_upstream(upstream, track)
}

fn commits_phrase(n: u32) -> String {
    format!("{n} commit{}", if n == 1 { "" } else { "s" })
}

/// Checks whether `branch` is up to date with its remote after switching to it, fetching its
/// upstream ref first when one is configured.
pub(crate) fn switch_status(workspace: &Path, branch: &str, create: bool) -> String {
    if create {
        return format!("Switched to new branch {branch}");
    }
    let Some(local) = branch_upstream(workspace, branch) else {
        return format!("Switched to {branch} — no remote tracking branch");
    };
    let remote = run(git(workspace).args(["config", "--get", &format!("branch.{branch}.remote")]))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let merge = run(git(workspace).args(["config", "--get", &format!("branch.{branch}.merge")]))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut fetched = true;
    let mut remote_gone = false;
    if let (Some(remote), Some(merge)) = (remote, merge) {
        let remote_branch = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        match run_bounded(
            git(workspace).args(["fetch", "--no-tags", "-q", &remote, remote_branch]),
            FETCH_TIMEOUT,
        ) {
            Ok(_) => {}
            Err(err) if err.contains("couldn't find remote ref") => {
                remote_gone = true;
            }
            Err(_) => {
                fetched = false;
            }
        }
    }
    let mut status = branch_upstream(workspace, branch).unwrap_or(local);
    if remote_gone {
        status.gone = true;
    }
    let suffix = if fetched { "" } else { " (remote unreachable)" };
    if status.gone {
        format!("Switched to {branch} — upstream {} is gone", status.name)
    } else if status.ahead == 0 && status.behind == 0 {
        format!("Switched to {branch} — up to date with {}{suffix}", status.name)
    } else if status.ahead == 0 {
        format!(
            "Switched to {branch} — behind {} by {} (use /pull){suffix}",
            status.name,
            commits_phrase(status.behind)
        )
    } else if status.behind == 0 {
        format!(
            "Switched to {branch} — ahead of {} by {}{suffix}",
            status.name,
            commits_phrase(status.ahead)
        )
    } else {
        format!(
            "Switched to {branch} — {} ahead, {} behind {} (use /pull){suffix}",
            status.ahead, status.behind, status.name
        )
    }
}

/// Pulls `workspace`'s current branch from its configured remote, returning a short summary.
pub(crate) fn pull(workspace: &Path) -> Result<String, String> {
    let branch = crate::discover_git_info(workspace).1;
    let before = run(git(workspace).args(["rev-parse", "--verify", "HEAD"]))
        .ok()
        .map(|s| s.trim().to_owned());
    run_bounded(git(workspace).args(["pull", "--no-edit"]), PULL_TIMEOUT)?;
    let after = run(git(workspace).args(["rev-parse", "--verify", "HEAD"]))
        .ok()
        .map(|s| s.trim().to_owned());
    let pulled = match (before.as_deref(), after.as_deref()) {
        (Some(before), Some(after)) if before != after => {
            let range = format!("{before}..{after}");
            run(git(workspace).args(["rev-list", "--count", &range]))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(1)
        }
        _ => 0,
    };
    Ok(match (pulled, branch) {
        (0, Some(branch)) => format!("{branch} is already up to date"),
        (0, None) => "Already up to date".to_owned(),
        (n, Some(branch)) => format!("Pulled {} on {branch}", commits_phrase(n)),
        (n, None) => format!("Pulled {}", commits_phrase(n)),
    })
}

/// Refuses what git wouldn't take for a branch's name, or would take for an option.
fn check_name(workspace: &Path, branch: &str) -> Result<(), String> {
    let check = ["check-ref-format", "--branch", branch];
    match run(git(workspace).args(check)) {
        Ok(_) if !branch.starts_with(['-', '@']) => Ok(()),
        _ => Err(format!("\"{branch}\" can't be a branch's name")),
    }
}

/// Puts `workspace` on `branch`, a new one from where it is now if `create`.
pub(crate) fn switch(workspace: &Path, branch: &str, create: bool) -> Result<(), String> {
    check_name(workspace, branch)?;
    let create = create.then_some("-c");
    run(git(workspace)
        .args(["switch", "-q"])
        .args(create)
        .arg(branch))
    .map(drop)
}

/// Checks `branch` out in a new folder in `worktrees`, named after the repository and it.
pub(crate) fn add_worktree(
    workspace: &Path,
    branch: &str,
    create: bool,
    worktrees: &Path,
) -> Result<PathBuf, String> {
    check_name(workspace, branch)?;
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = PathBuf::from(run(git(workspace).args(common))?.trim_end());
    let repository = common.parent().and_then(Path::file_name);
    let repository = repository.unwrap_or_default().to_string_lossy();
    let folder = worktrees.join(format!("{repository}-{}", branch.replace('/', "-")));
    let mut add = git(workspace);
    add.args(["worktree", "add", "-q"]);
    if create {
        add.args(["-b", branch]).arg(&folder);
    } else {
        add.arg(&folder).arg(branch);
    }
    run(&mut add)?;
    folder.canonicalize().map_err(|err| err.to_string())
}

/// How long listing a workspace's files may take. Past it a turn goes uncounted.
const SNAPSHOT_MAX: Duration = Duration::from_secs(5);

/// A repository's files as a turn starts, to count what it changes.
///
/// They're written as a git tree, with an index and objects of its own in a temporary folder:
/// the repository's are only read. It has new files too and leaves out ignored ones, and a
/// commit in the turn makes no difference.
struct Snapshot {
    workspace: PathBuf,
    root: PathBuf,
    dir: PathBuf,
    /// The repository's objects, which the tree builds on.
    objects: String,
    branch: Option<String>,
    tree: String,
}

impl Snapshot {
    fn take(workspace: &Path) -> Option<Self> {
        let path = |of: &[&str]| -> Option<String> {
            let args = ["rev-parse", "--path-format=absolute"];
            let found = run(git(workspace).args(args).args(of)).ok()?;
            Some(found.trim_end().to_owned())
        };
        let index = path(&["--git-path", "index"])?;
        let mut snapshot = Self {
            workspace: workspace.to_owned(),
            root: path(&["--show-toplevel"])?.into(),
            dir: std::env::temp_dir().join(format!("armada-turn-{}", armada_proto::new_id())),
            objects: path(&["--git-path", "objects"])?,
            branch: crate::discover_git_info(workspace).1,
            tree: String::new(),
        };
        std::fs::create_dir_all(snapshot.dir.join("objects")).ok()?;
        // Spares hashing what hasn't changed. A new repository has none.
        let _ = std::fs::copy(index, snapshot.dir.join("index"));
        snapshot.tree = snapshot.write_tree()?;
        Some(snapshot)
    }

    /// `git` with the snapshot's own index and objects.
    fn git(&self) -> Command {
        let mut git = git(&self.workspace);
        git.env("GIT_INDEX_FILE", self.dir.join("index"))
            .env("GIT_OBJECT_DIRECTORY", self.dir.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.objects);
        git
    }

    /// Writes the files as they are now, and returns their tree.
    fn write_tree(&self) -> Option<String> {
        let mut add = self.git();
        // Git LFS would store changed files in the repository.
        for off in [
            "core.fsmonitor=false",
            "filter.lfs.clean=",
            "filter.lfs.process=",
            "filter.lfs.required=false",
        ] {
            add.args(["-c", off]);
        }
        add.args(["add", "-A", "--", ":/"]);
        let mut add = add
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = add.try_wait().ok()? {
                break status;
            }
            if started.elapsed() > SNAPSHOT_MAX {
                let _ = add.kill();
                let _ = add.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if !status.success() {
            return None;
        }
        Some(
            run(self.git().arg("write-tree"))
                .ok()?
                .trim_end()
                .to_owned(),
        )
    }

    /// Resolve tool arguments relative to the workspace. Git reports names relative to the
    /// checkout, which may be an ancestor. Deleted files need not exist any more.
    fn relative_path(&self, path: &str) -> Option<PathBuf> {
        let absolute = self.workspace.join(path);
        let mut relative = PathBuf::new();
        for component in absolute.strip_prefix(&self.root).ok()?.components() {
            match component {
                std::path::Component::Normal(name) => relative.push(name),
                std::path::Component::ParentDir if relative.pop() => {}
                _ => return None,
            }
        }
        Some(relative)
    }

    /// Intersect successful edits with actual changes. Neither an edit request alone nor
    /// an unrelated change during the turn is enough to count a file.
    fn changes(&self, edited: &HashSet<String>) -> Option<TurnChanges> {
        let targets: HashSet<_> = edited
            .iter()
            .filter_map(|path| self.relative_path(path))
            .collect();
        if targets.is_empty() {
            return None;
        }
        if crate::discover_git_info(&self.workspace).1 != self.branch {
            return None;
        }
        let now = self.write_tree()?;
        let diff = ["diff-tree", "-r", "--numstat", "--no-renames", "-z"];
        let changed = run(self.git().args(diff).args([&self.tree, &now])).ok()?;
        let mut changes = TurnChanges::default();
        for file in numstat(&changed) {
            if targets.contains(Path::new(&file.path)) {
                changes.lines += file.lines;
                changes.paths.insert(file.path);
            }
        }
        (!changes.paths.is_empty()).then_some(changes)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Counts the lines a turn changes, from its start until [`Counter::finish`].
///
/// The first look at the files runs beside the turn, which takes longer than that to get to
/// its first tool call.
pub(crate) struct Counter {
    before: mpsc::Receiver<Option<Snapshot>>,
    pub(crate) edits: crate::parts::Edits,
}

impl Counter {
    pub(crate) fn start(workspace: PathBuf) -> Self {
        let (send, before) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(Snapshot::take(&workspace));
        });
        Self {
            before,
            edits: Default::default(),
        }
    }

    /// The lines changed since the start: `None` outside a repository, or when it can't tell.
    pub(crate) fn finish(self) -> Option<TurnChanges> {
        self.before.recv().ok()??.changes(&self.edits.completed)
    }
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

    #[test]
    fn both_ends_of_a_move_survive_even_if_the_source_is_gone() {
        let repo = Repo::new();
        let before = Snapshot::take(&repo.0).unwrap();
        std::fs::rename(repo.0.join("f"), repo.0.join("sub/a, b")).unwrap();
        let edited = ["f".into(), "sub/a, b".into()].into();
        let changes = before.changes(&edited).unwrap();
        assert_eq!(changes.paths, ["f".into(), "sub/a, b".into()].into());
        assert_eq!(
            changes.lines,
            LineChanges {
                added: 3,
                removed: 3
            }
        );
    }

    #[test]
    fn a_turn_counts_only_edited_paths_that_actually_changed() {
        let repo = Repo::new();
        // Changes from before the turn aren't its own.
        repo.write("f", "a\nb\nc\nmine\n");
        repo.write("draft", "mine\n");
        let index = std::fs::read(repo.0.join(".git/index")).unwrap();
        let objects = repo.git(&["count-objects"]);
        let before = Snapshot::take(&repo.0.join("sub")).unwrap();
        let edited = HashSet::from([
            "../f".to_owned(),
            "./new".to_owned(),
            repo.0.join("sub/new").display().to_string(),
            "../draft".to_owned(),
            "../noise.log".to_owned(),
            "/elsewhere/unrelated".to_owned(),
        ]);
        assert_eq!(before.changes(&edited), None);
        repo.write("f", "a\nB\nc\nmine\n");
        repo.write("sub/new", "x\ny\n");
        repo.write("noise.log", "x\n");
        repo.write("unrelated", "someone else's work\n");
        assert_eq!(before.changes(&HashSet::new()), None);
        let lines = LineChanges {
            added: 3,
            removed: 1,
        };
        let changes = before.changes(&edited).unwrap();
        assert_eq!(changes.lines, lines);
        assert_eq!(changes.paths, ["f".into(), "sub/new".into()].into());
        assert_eq!(std::fs::read(repo.0.join(".git/index")).unwrap(), index);
        assert_eq!(
            repo.git(&["count-objects"]),
            objects,
            "the repository is left alone"
        );

        repo.commit();
        assert_eq!(
            before.changes(&edited),
            Some(changes),
            "committing changes no files"
        );
        repo.git(&["switch", "-q", "-c", "other"]);
        assert_eq!(before.changes(&edited), None, "another branch's files");
        let dir = before.dir.clone();
        drop(before);
        assert!(!dir.exists());

        assert!(Snapshot::take(Path::new("/")).is_none());
        assert_eq!(Counter::start("/nowhere".into()).finish(), None);
    }

    #[test]
    fn branches_switch_and_get_worktrees() {
        let repo = Repo::new();
        let names = |repo: &Repo| -> Vec<_> {
            let branches = branches(&repo.0).unwrap().into_iter();
            branches.map(|b| (b.name, b.checkout.is_some())).collect()
        };
        switch(&repo.0, "feat/a", true).unwrap();
        repo.write("f", "theirs\n");
        repo.commit();
        switch(&repo.0, "main", false).unwrap();
        assert!(names(&repo).contains(&("feat/a".into(), false)));
        assert!(names(&repo).contains(&("main".into(), true)));

        // Never over what isn't committed.
        repo.write("f", "mine\n");
        let refused = switch(&repo.0, "feat/a", false).unwrap_err();
        assert!(refused.contains("would be overwritten"), "{refused}");
        assert_eq!(std::fs::read_to_string(repo.0.join("f")).unwrap(), "mine\n");
        for name in ["-f", "a b", "", "@{-1}"] {
            assert!(switch(&repo.0, name, true).is_err(), "{name}");
        }

        let worktrees = repo.0.join("sub/trees");
        let added = add_worktree(&repo.0, "feat/a", false, &worktrees).unwrap();
        let folder = repo.0.file_name().unwrap().to_str().unwrap();
        assert_eq!(added, worktrees.join(format!("{folder}-feat-a")));
        assert_eq!(
            std::fs::read_to_string(added.join("f")).unwrap(),
            "theirs\n"
        );
        // From a worktree too, still named after the repository.
        let another = add_worktree(&added, "b", true, &worktrees).unwrap();
        assert_eq!(another, worktrees.join(format!("{folder}-b")));
        assert!(names(&repo).iter().all(|(_, checked_out)| *checked_out));
        assert!(branches(Path::new("/")).is_err());
    }

    #[test]
    fn switch_status_and_pull_track_remote_updates() {
        let root = std::env::temp_dir().join(format!("armada-remote-{}", armada_proto::new_id()));
        let bare = root.join("origin.git");
        let work = root.join("work");
        let peer = root.join("peer");
        std::fs::create_dir_all(&bare).unwrap();
        let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let run_in = |dir: &Path, args: &[&str]| run(git(dir).args(me).args(args)).unwrap();

        run_in(&bare, &["init", "-q", "--bare", "-b", "main"]);
        run(Command::new("git").args([
            "clone",
            "-q",
            bare.to_str().unwrap(),
            work.to_str().unwrap(),
        ]))
        .unwrap();
        std::fs::write(work.join("f"), "one\n").unwrap();
        run_in(&work, &["add", "-A"]);
        run_in(&work, &["commit", "-q", "--no-gpg-sign", "-m", "init"]);
        run_in(&work, &["push", "-q", "-u", "origin", "main"]);

        // Up to date right after pushing.
        let listed = branches(&work).unwrap();
        let main = listed.iter().find(|b| b.name == "main").unwrap();
        let upstream = main.upstream.as_ref().unwrap();
        assert_eq!(upstream.name, "origin/main");
        assert!(upstream.is_up_to_date());
        assert_eq!(
            switch_status(&work, "main", false),
            "Switched to main — up to date with origin/main"
        );
        assert_eq!(pull(&work).unwrap(), "main is already up to date");

        // Another clone pushes a commit: switch_status fetches and reports behind.
        run(Command::new("git").args([
            "clone",
            "-q",
            bare.to_str().unwrap(),
            peer.to_str().unwrap(),
        ]))
        .unwrap();
        std::fs::write(peer.join("f"), "two\n").unwrap();
        run_in(&peer, &["add", "-A"]);
        run_in(&peer, &["commit", "-q", "--no-gpg-sign", "-m", "remote"]);
        run_in(&peer, &["push", "-q", "origin", "main"]);

        let behind = switch_status(&work, "main", false);
        assert_eq!(
            behind,
            "Switched to main — behind origin/main by 1 commit (use /pull)"
        );
        let listed = branches(&work).unwrap();
        let upstream = listed
            .iter()
            .find(|b| b.name == "main")
            .unwrap()
            .upstream
            .as_ref()
            .unwrap();
        assert_eq!((upstream.ahead, upstream.behind), (0, 1));
        assert_eq!(upstream.short_status(), "1 behind");

        // Pull brings main up to date.
        assert_eq!(pull(&work).unwrap(), "Pulled 1 commit on main");
        assert_eq!(std::fs::read_to_string(work.join("f")).unwrap(), "two\n");
        assert_eq!(
            switch_status(&work, "main", false),
            "Switched to main — up to date with origin/main"
        );

        // Local commit ahead of remote.
        std::fs::write(work.join("f"), "three\n").unwrap();
        run_in(&work, &["add", "-A"]);
        run_in(&work, &["commit", "-q", "--no-gpg-sign", "-m", "local"]);
        assert_eq!(
            switch_status(&work, "main", false),
            "Switched to main — ahead of origin/main by 1 commit"
        );

        // Local branch without an upstream.
        switch(&work, "local-only", true).unwrap();
        assert_eq!(
            switch_status(&work, "local-only", true),
            "Switched to new branch local-only"
        );
        assert_eq!(
            switch_status(&work, "local-only", false),
            "Switched to local-only — no remote tracking branch"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
