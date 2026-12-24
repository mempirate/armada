//! `@` references to files and to other threads across workspaces: the list the composer
//! completes them from, and how they show in prompts. A prompt carries a file as plain text
//! (`@src/main.rs`) and a thread as a link with its id (see [`armada_proto::links`]), which
//! the composer shows as a chip.
#![forbid(unsafe_code)]

use std::ops::Range;
use std::path::Path;

use armada_proto::fuzzy::path_name_at;
use armada_proto::links::{
    ARTIFACT_SCHEME, THREAD_SCHEME, artifact_link, artifact_links, thread_link, thread_links,
};
use armada_proto::{ArtifactStorage, ArtifactSummary, ClientRequest, ThreadRef, workspace_name};
use rune::{
    Align, El, Key, KeyEvent, Mark, MarkRange, Mods, PillStyle, Side, Span, TextEdit, icon,
};
use rune_kit::{Kit, PopupItem, PopupList};

use crate::AppState;
use crate::fuzzy::{highlighted_label, match_path, query_chars};
use crate::glyph;
use crate::palette::nav_step;

/// The most threads the list shows, over the files.
const MAX_THREADS: usize = 5;
/// The most artifacts the list shows, over the files.
const MAX_ARTIFACTS: usize = 5;

/// The reference being typed in the composer.
pub(crate) struct Mention {
    /// Where its `@` is in the draft.
    at: usize,
    /// What follows the `@`, up to the caret.
    query: String,
    /// The threads whose titles match, the latest active first.
    threads: Vec<ThreadRef>,
    /// The artifacts whose titles or paths match, workspace-first then latest updated.
    artifacts: Vec<ArtifactSummary>,
    /// The files armadad found for it, best first.
    files: Vec<String>,
    /// The highlighted row: threads, then artifacts, then files.
    active: usize,
    /// Esc closed the list.
    dismissed: bool,
}

/// Whether an `@` after `before` can start a reference, unlike the one in an email address.
fn starts_reference(before: &str) -> bool {
    before
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '`'))
}

/// The reference the caret is in or right after: where its `@` is, and what follows up to the
/// caret.
fn typed(edit: &TextEdit) -> Option<(usize, &str)> {
    if edit.anchor != edit.focus {
        return None;
    }
    let before = edit.text.get(..edit.focus)?;
    let word = before.trim_end_matches(|c: char| !c.is_whitespace()).len();
    let (at, _) = before[word..]
        .match_indices('@')
        .map(|(i, at)| (word + i, at))
        .find(|(i, _)| starts_reference(&before[..*i]))?;
    if edit.pills().any(|(pill, _)| pill.contains(&at)) {
        return None;
    }
    let query = &before[at + 1..];
    (!query.starts_with('"')).then_some((at, query))
}

/// The references in `text` to files that exist, and the path each names.
pub(crate) fn references(text: &str, workspace: Option<&Path>) -> Vec<(Range<usize>, String)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find('@').map(|i| from + i) {
        let rest = &text[at + 1..];
        from = at + 1;
        if !starts_reference(&text[..at]) {
            continue;
        }
        let (path, len) = match rest.strip_prefix('"') {
            Some(quoted) => match quoted.find('"') {
                Some(end) => (&quoted[..end], end + 2),
                None => continue,
            },
            None => {
                let word = rest.split(char::is_whitespace).next().unwrap_or_default();
                let path = word.trim_end_matches(|c: char| ".,;:!?)]}'\"`".contains(c));
                (path, path.len())
            }
        };
        if crate::local_link_path(workspace, path).is_some() {
            found.push((at..from + len, path.to_owned()));
            from += len;
        }
    }
    found
}

/// Where `query` (typed without spaces) is in `title`, ignoring case and spaces: the matched
/// characters' byte positions.
fn match_title(title: &str, query: &[char]) -> Option<Vec<usize>> {
    let chars: Vec<(usize, char)> = title
        .char_indices()
        .filter(|(_, c)| !c.is_whitespace())
        .map(|(at, c)| (at, c.to_lowercase().next().unwrap_or(c)))
        .collect();
    if query.is_empty() {
        return Some(Vec::new());
    }
    let found = chars
        .windows(query.len())
        .find(|window| window.iter().map(|(_, c)| c).eq(query))?;
    Some(found.iter().map(|(at, _)| *at).collect())
}

/// All `[@Title](thread:<id>)` and `[@Title](artifact:<id>)` references in source order.
fn ordered_links(text: &str) -> Vec<(Range<usize>, &str, &'static str, &str)> {
    let mut all: Vec<_> = thread_links(text)
        .into_iter()
        .map(|l| (l.at, l.label, THREAD_SCHEME, l.id))
        .chain(
            artifact_links(text)
                .into_iter()
                .map(|l| (l.at, l.label, ARTIFACT_SCHEME, l.id)),
        )
        .collect();
    all.sort_by_key(|(at, ..)| at.start);
    all
}

/// `text` as a prompt shows it, and what its references open: a file's path, thread, or artifact.
pub(crate) fn shown(text: &str, workspace: Option<&Path>) -> (String, Vec<(Range<usize>, String)>) {
    let (mut shown, mut targets) = (String::with_capacity(text.len()), Vec::new());
    let add = |shown: &mut String, plain: &str| {
        let base = shown.len();
        shown.push_str(plain);
        references(plain, workspace)
            .into_iter()
            .map(|(at, path)| (base + at.start..base + at.end, path))
            .collect::<Vec<_>>()
    };
    let mut from = 0;
    for (at, label, scheme, id) in ordered_links(text) {
        if at.start < from {
            continue;
        }
        targets.extend(add(&mut shown, &text[from..at.start]));
        let start = shown.len();
        shown.push_str(label);
        targets.push((start..shown.len(), format!("{scheme}{id}")));
        from = at.end;
    }
    targets.extend(add(&mut shown, &text[from..]));
    (shown, targets)
}

/// A draft of prompt `text`, with its thread and artifact references as chips and the caret at the end.
pub(crate) fn draft_of(text: &str) -> TextEdit {
    let (mut plain, mut marks) = (String::with_capacity(text.len()), Vec::new());
    let mut from = 0;
    for (at, label, scheme, id) in ordered_links(text) {
        if at.start < from {
            continue;
        }
        plain.push_str(&text[from..at.start]);
        let start = plain.len();
        plain.push_str(label);
        let pill = if scheme == ARTIFACT_SCHEME {
            format!("{ARTIFACT_SCHEME}{id}")
        } else {
            id.to_owned()
        };
        marks.push(MarkRange {
            start,
            end: plain.len(),
            mark: Mark::Pill(pill),
        });
        from = at.end;
    }
    plain.push_str(&text[from..]);
    let end = plain.len();
    let mut draft = TextEdit::from_parts(plain, marks, Vec::new());
    draft.set_caret(end);
    draft
}

/// The prompt a draft makes: its text, with chips as links to their threads or artifacts.
pub(crate) fn prompt_of(draft: &TextEdit) -> String {
    let mut prompt = String::with_capacity(draft.text.len());
    let mut from = 0;
    for (at, id) in draft.pills() {
        prompt.push_str(&draft.text[from..at.start]);
        let title = draft.text[at.clone()].trim_start_matches('@');
        if let Some(aid) = id.strip_prefix(ARTIFACT_SCHEME) {
            prompt.push_str(&artifact_link(aid, title));
        } else {
            prompt.push_str(&thread_link(id, title));
        }
        from = at.end;
    }
    prompt.push_str(&draft.text[from..]);
    prompt
}

/// How the composer shows a reference to a thread or an artifact.
pub(crate) fn chip(k: &Kit) -> impl Fn(&str) -> PillStyle + 'static {
    let thread = PillStyle::new()
        .bg(k.c.layer_03)
        .fg(k.c.text_base)
        .icon(glyph::INBOX);
    let artifact = PillStyle::new()
        .bg(k.c.layer_03)
        .fg(k.c.text_base)
        .icon(glyph::FILE);
    move |id| {
        if id.starts_with(ARTIFACT_SCHEME) {
            artifact
        } else {
            thread
        }
    }
}

/// Colors the references in the composer's draft.
pub(crate) fn draft_spans(s: &AppState, k: &Kit) -> Vec<Span> {
    if !s.draft.text.contains('@') {
        return Vec::new();
    }
    let workspace = s.new_thread_workspace();
    references(&s.draft.text, workspace.as_deref().map(Path::new))
        .into_iter()
        .map(|(at, _)| Span::new(at.start, at.end).color(k.c.text_accent))
        .collect()
}

impl AppState {
    /// Other open threads across all workspaces matching `query` (by title or workspace + title),
    /// with the current workspace's threads first and the latest active first within each group.
    fn matching_threads(&self, query: &[char]) -> Vec<ThreadRef> {
        let workspace = self.new_thread_workspace();
        let current = self.current_thread().map(|t| t.id.as_str());
        let mut found: Vec<_> = self
            .threads
            .iter()
            .filter(|t| !t.archived && Some(t.id.as_str()) != current)
            .filter(|t| {
                match_title(&t.title, query).is_some()
                    || match_title(
                        &format!("{} {}", workspace_name(&t.workspace), t.title),
                        query,
                    )
                    .is_some()
            })
            .collect();
        found.sort_by_key(|t| {
            let same_workspace = workspace.as_deref() == Some(t.workspace.as_str());
            std::cmp::Reverse((same_workspace, t.last_activity()))
        });
        found
            .into_iter()
            .take(MAX_THREADS)
            .map(|t| ThreadRef {
                id: t.id.clone(),
                title: t.title.clone(),
                workspace: Some(t.workspace.clone()),
            })
            .collect()
    }

    /// Artifacts matching `query` by title or repo path, current workspace first then newest.
    fn matching_artifacts(&self, query: &[char]) -> Vec<ArtifactSummary> {
        let workspace = self.new_thread_workspace();
        let mut found: Vec<_> = self
            .artifacts
            .iter()
            .filter(|a| {
                let repo_path = match &a.storage {
                    ArtifactStorage::Repo { path } => path.as_str(),
                    ArtifactStorage::Global => "",
                };
                match_title(&a.title, query).is_some()
                    || (!repo_path.is_empty() && match_title(repo_path, query).is_some())
            })
            .collect();
        found.sort_by_key(|a| {
            let same_workspace = workspace.as_deref() == Some(a.workspace.as_str());
            std::cmp::Reverse((same_workspace, a.updated_at))
        });
        found.into_iter().take(MAX_ARTIFACTS).cloned().collect()
    }

    /// After an edit of the draft: finds the threads and artifacts matching the reference being
    /// typed, if any, and asks armadad for the files.
    pub(crate) fn sync_mention(&mut self) {
        let Some((at, query)) = typed(&self.draft) else {
            self.mention = None;
            return;
        };
        let query = query.to_owned();
        let mut mention = match self.mention.take() {
            Some(mention) if mention.at == at => mention,
            _ => Mention {
                at,
                query: String::new(),
                threads: Vec::new(),
                artifacts: Vec::new(),
                files: Vec::new(),
                active: 0,
                dismissed: false,
            },
        };
        // Until the answer comes, what was found before and still matches.
        let wanted = query_chars(&query);
        mention.files.retain(|f| match_path(f, &wanted).is_some());
        mention.threads = self.matching_threads(&wanted);
        mention.artifacts = self.matching_artifacts(&wanted);
        mention.active = 0;
        mention.query.clone_from(&query);
        self.mention = Some(mention);
        if let Some(workspace) = self.new_thread_workspace()
            && let Some(tx) = &self.cmd_tx
        {
            let _ = tx.send(ClientRequest::SearchFiles { workspace, query });
        }
    }

    /// Takes armadad's answer to a search; returns whether it was for what's typed now.
    pub(crate) fn files_found(&mut self, workspace: &str, query: &str, files: Vec<String>) -> bool {
        let here = self.new_thread_workspace().as_deref() == Some(workspace);
        match &mut self.mention {
            Some(mention) if here && mention.query == query => {
                mention.files = files;
                // Threads and artifacts were there already: a choice among them stays.
                let prefix = mention.threads.len() + mention.artifacts.len();
                mention.active = mention.active.min(prefix);
                if mention.active == prefix && mention.files.is_empty() {
                    mention.active = 0;
                }
                true
            }
            _ => false,
        }
    }

    /// The reference whose list shows: the caret is still at it, and there's something to
    /// choose.
    pub(crate) fn open_mention(&self) -> Option<&Mention> {
        let mention = self.mention.as_ref()?;
        let complete = mention.threads.is_empty()
            && mention.artifacts.is_empty()
            && matches!(mention.files.as_slice(), [only] if *only == mention.query);
        let here = typed(&self.draft) == Some((mention.at, mention.query.as_str()));
        (here && !mention.dismissed && mention.count() > 0 && !complete).then_some(mention)
    }

    /// Esc: closes the list. Returns whether it was open.
    pub(crate) fn dismiss_mention(&mut self) -> bool {
        let open = self.open_mention().is_some();
        if open && let Some(mention) = &mut self.mention {
            mention.dismissed = true;
        }
        open
    }

    /// A key in the composer while the list is open: ↑/↓ move, Enter or Tab choose. Returns
    /// whether it was one of the list's.
    pub(crate) fn mention_key(&mut self, ev: &KeyEvent) -> bool {
        let Some(mention) = self.open_mention() else {
            return false;
        };
        let (active, count) = (mention.active, mention.count());
        let plain = ev.mods == Mods::default();
        if plain && matches!(ev.key, Key::Enter | Key::Tab) {
            let active = active.min(count - 1);
            if active < mention.threads.len() {
                self.choose_thread(&mention.threads[active].id.clone());
            } else if active < mention.threads.len() + mention.artifacts.len() {
                let idx = active - mention.threads.len();
                self.choose_artifact(&mention.artifacts[idx].id.clone());
            } else {
                let file = mention.files[active - mention.threads.len() - mention.artifacts.len()]
                    .clone();
                self.choose_file(&file, ev.key == Key::Tab);
            }
            return true;
        }
        if ev.key == Key::Tab {
            return false;
        }
        let Some(step) = nav_step(ev, false) else {
            return false;
        };
        if let Some(mention) = &mut self.mention {
            mention.active = step.target(Some(active), count, true).unwrap_or(0);
        }
        true
    }

    /// Where the word the caret is in ends.
    fn word_end(&self) -> usize {
        let rest = &self.draft.text[self.draft.focus..];
        self.draft.focus + rest.find(char::is_whitespace).unwrap_or(rest.len())
    }

    /// Completes the reference being typed to thread `id`, as a chip.
    fn choose_thread(&mut self, id: &str) {
        let Some((at, thread)) = self.open_mention().and_then(|m| {
            let thread = m.threads.iter().find(|t| t.id == id)?;
            Some((m.at, thread.clone()))
        }) else {
            return;
        };
        let end = self.word_end();
        let last = end == self.draft.text.len();
        self.draft.undo_group(|draft| {
            draft.replace_with_pill(at..end, thread.id, &format!("@{}", thread.title));
            if last {
                draft.insert(" ");
            }
        });
        self.mention = None;
    }

    /// Completes the reference being typed to artifact `id`, as a chip.
    fn choose_artifact(&mut self, id: &str) {
        let Some((at, artifact)) = self.open_mention().and_then(|m| {
            let artifact = m.artifacts.iter().find(|a| a.id == id)?;
            Some((m.at, artifact.clone()))
        }) else {
            return;
        };
        let end = self.word_end();
        let last = end == self.draft.text.len();
        self.draft.undo_group(|draft| {
            draft.replace_with_pill(
                at..end,
                format!("{ARTIFACT_SCHEME}{}", artifact.id),
                &format!("@{}", artifact.title),
            );
            if last {
                draft.insert(" ");
            }
        });
        self.mention = None;
    }

    /// Completes the reference being typed to `file`. With `descend`, a folder's own files are
    /// listed next.
    fn choose_file(&mut self, file: &str, descend: bool) {
        let Some(at) = self.open_mention().map(|m| m.at) else {
            return;
        };
        let spaced = file.contains(char::is_whitespace);
        let descend = descend && file.ends_with('/') && !spaced;
        let mut reference = if spaced {
            format!("@\"{file}\"")
        } else {
            format!("@{file}")
        };
        let end = self.word_end();
        if !descend && end == self.draft.text.len() {
            reference.push(' ');
        }
        self.draft.undo_group(|draft| {
            draft.set_selection(at, end);
            draft.insert(&reference);
        });
        self.mention = None;
        if descend {
            self.sync_mention();
        }
    }
}

impl Mention {
    fn count(&self) -> usize {
        self.threads.len() + self.artifacts.len() + self.files.len()
    }
}

/// The list of threads, artifacts and files over the composer.
pub(crate) fn build_list(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(mention) = s.open_mention() else {
        return;
    };
    let query = query_chars(&mention.query);
    let current_workspace = s.new_thread_workspace();
    let threads = mention.threads.iter().map(|thread| {
        let matched = match_title(&thread.title, &query).unwrap_or_default();
        let description = match thread.workspace.as_deref() {
            Some(ws) if current_workspace.as_deref() != Some(ws) => {
                format!("Thread · {}", workspace_name(ws))
            }
            _ => "Thread".to_owned(),
        };
        PopupItem::new(
            format!("{THREAD_SCHEME}{}", thread.id),
            thread.title.clone(),
        )
        .label_with(highlighted_label(&thread.title, &matched, k))
        .description(description)
        .leading(icon(glyph::INBOX, 14.0).color(k.c.icon_muted).a11y_hidden())
    });
    let artifacts = mention.artifacts.iter().map(|artifact| {
        let matched = match_title(&artifact.title, &query).unwrap_or_default();
        let description = match &artifact.storage {
            ArtifactStorage::Repo { path } => format!("Artifact · {path}"),
            ArtifactStorage::Global => {
                if current_workspace.as_deref() != Some(artifact.workspace.as_str()) {
                    format!("Artifact · {}", workspace_name(&artifact.workspace))
                } else {
                    "Artifact".to_owned()
                }
            }
        };
        PopupItem::new(
            format!("{ARTIFACT_SCHEME}{}", artifact.id),
            artifact.title.clone(),
        )
        .label_with(highlighted_label(&artifact.title, &matched, k))
        .description(description)
        .leading(icon(glyph::FILE, 14.0).color(k.c.icon_muted).a11y_hidden())
    });
    let files = mention.files.iter().map(|path| {
        let name_at = path_name_at(path);
        let (folder, name) = path.split_at(name_at);
        let matched = match_path(path, &query).map_or_else(Vec::new, |m| m.byte_positions);
        let in_name: Vec<usize> = matched
            .into_iter()
            .filter_map(|at| at.checked_sub(name_at))
            .collect();
        let glyph = if name.ends_with('/') {
            glyph::FOLDER
        } else {
            glyph::FILE
        };
        PopupItem::new(path.clone(), path.clone())
            .label_with(highlighted_label(name, &in_name, k))
            .description(folder.trim_end_matches('/'))
            .leading(icon(glyph, 14.0).color(k.c.icon_muted).a11y_hidden())
    });
    PopupList::new("mention-list", "composer-box")
        .label("Threads, artifacts and files")
        .anchored("composer-box", Side::Top, Align::Start, 6.0)
        .width(480.0)
        .max_height(260.0)
        .items(threads.chain(artifacts).chain(files))
        .active(Some(mention.active))
        .on_active(|s: &mut AppState, i| {
            if let Some(mention) = &mut s.mention {
                mention.active = i;
            }
        })
        .on_choose(|s: &mut AppState, chosen: &str, _| {
            if let Some(id) = chosen.strip_prefix(THREAD_SCHEME) {
                s.choose_thread(id);
            } else if let Some(id) = chosen.strip_prefix(ARTIFACT_SCHEME) {
                s.choose_artifact(id);
            } else {
                s.choose_file(chosen, false);
            }
        })
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_is_typed_after_a_space_but_not_in_an_address() {
        let at = |text: &str| {
            let mut edit = TextEdit::new(text);
            edit.set_caret(text.len());
            typed(&edit).map(|(at, query)| (at, query.to_owned()))
        };
        assert_eq!(at("@"), Some((0, String::new())));
        assert_eq!(at("fix (@src/ma"), Some((5, "src/ma".into())));
        assert_eq!(at("see @node/@types/x"), Some((4, "node/@types/x".into())));
        assert_eq!(at("mail me@example"), None);
        assert_eq!(at("@src/main.rs "), None);
        assert_eq!(at("@\"my notes.md\""), None);
    }

    #[test]
    fn threads_are_found_by_title_and_sent_as_links() {
        let at = |query: &str| match_title("Fix Load Shedding", &query_chars(query));
        assert_eq!(at("load"), Some(vec![4, 5, 6, 7]));
        assert_eq!(at("loads"), Some(vec![4, 5, 6, 7, 9]));
        assert_eq!(at("fls"), None);

        let prompt = "Ask [@Load Shedding](thread:t-1) about @AGENTS.md";
        let draft = draft_of(prompt);
        assert_eq!(draft.text, "Ask @Load Shedding about @AGENTS.md");
        assert_eq!(prompt_of(&draft), prompt);
        let here = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
        let (text, targets) = shown(prompt, Some(here));
        let targets: Vec<_> = targets
            .iter()
            .map(|(at, to)| (&text[at.clone()], to.as_str()))
            .collect();
        assert_eq!(
            targets,
            [
                ("@Load Shedding", "thread:t-1"),
                ("@AGENTS.md", "AGENTS.md")
            ]
        );
        // A chip with the caret right after it isn't a reference being typed.
        assert_eq!(typed(&draft_of("[@Fix](thread:t-1)")), None);

        // Artifact chips round-trip cleanly alongside thread chips and file references.
        let mixed = "Compare [@Load Shedding](thread:t-1) with [@Rollout Plan](artifact:a-1) and @AGENTS.md";
        let draft = draft_of(mixed);
        assert_eq!(draft.text, "Compare @Load Shedding with @Rollout Plan and @AGENTS.md");
        assert_eq!(prompt_of(&draft), mixed);
        let (text, targets) = shown(mixed, Some(here));
        let targets: Vec<_> = targets
            .iter()
            .map(|(at, to)| (&text[at.clone()], to.as_str()))
            .collect();
        assert_eq!(
            targets,
            [
                ("@Load Shedding", "thread:t-1"),
                ("@Rollout Plan", "artifact:a-1"),
                ("@AGENTS.md", "AGENTS.md"),
            ]
        );
    }

    #[test]
    fn references_name_files_that_exist() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let text = "Read @src/main.rs:42, (@src/), @\"Cargo.toml\" and @nobody, not a@src.";
        let found: Vec<(&str, String)> = references(text, Some(here))
            .into_iter()
            .map(|(at, path)| (&text[at], path))
            .collect();
        assert_eq!(
            found,
            [
                ("@src/main.rs:42", "src/main.rs:42".into()),
                ("@src/", "src/".into()),
                ("@\"Cargo.toml\"", "Cargo.toml".to_owned()),
            ]
        );
    }
}
