//! Agent tools for creating, reading, updating, listing, and commenting on Armada Markdown
//! artifacts. Registered on Nanocode via [`ArmadaTools`] (`DynamicToolProvider`) and exposed to
//! Antigravity over the sibling `armada_artifacts` MCP server in [`crate::mcp`].

use std::fmt::Write;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use armada_proto::{
    ArtifactSnapshot, ArtifactStorage, ArtifactSummary, CommentAnchor, CommentAuthor,
    MAX_ARTIFACT_BYTES, is_id, workspace_name,
};
use nanocode::code_mode::runtime::DynamicToolProvider;
use nanocode::codex_tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolResult};
use nanocode::tool_contract::ToolDefinition;
use nanocode_sync::oneshot;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::threads;

pub(crate) const CREATE: &str = "create_artifact";
pub(crate) const READ: &str = "read_artifact";
pub(crate) const UPDATE: &str = "update_artifact";
pub(crate) const LIST: &str = "list_artifacts";
pub(crate) const REPLY_COMMENT: &str = "reply_artifact_comment";
pub(crate) const TOOLS: [&str; 5] = [CREATE, READ, UPDATE, LIST, REPLY_COMMENT];

/// Prefix of passive developer notices informing an agent that artifacts it previously viewed
/// changed on disk or in the UI.
pub(crate) const NOTICE_PREFIX: &str = "# Artifact updates\n";

/// Maximum bytes of an artifact body returned per `read_artifact` page (32 KiB stays well below
/// Codex's 12k-token tool-output truncation window; callers paginate with `offset`).
const READ_LIMIT: usize = 32 * 1024;
/// Maximum bytes of comments appended to page 0 of `read_artifact`.
const MAX_READ_COMMENTS_BYTES: usize = 16 * 1024;
/// Maximum comment threads rendered on page 0 of `read_artifact`.
const MAX_READ_COMMENTS: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TextEdit {
    pub(crate) old_text: String,
    pub(crate) new_text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ListScope {
    Thread,
    #[default]
    Workspace,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateArgs {
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) content: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) attach: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadArgs {
    #[serde(default)]
    pub(crate) artifact_id: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) include_comments: bool,
    #[serde(default)]
    pub(crate) offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateArgs {
    pub(crate) artifact_id: String,
    pub(crate) base_revision: u64,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) content: Option<String>,
    #[serde(default)]
    pub(crate) edits: Option<Vec<TextEdit>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListArgs {
    #[serde(default)]
    pub(crate) scope: ListScope,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplyArgs {
    pub(crate) artifact_id: String,
    pub(crate) comment_id: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) resolve: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Create(CreateArgs),
    Read(ReadArgs),
    Update(UpdateArgs),
    List(ListArgs),
    ReplyComment(ReplyArgs),
}

impl Call {
    pub(crate) fn parse(tool: &str, arguments: Value) -> Result<Self, String> {
        let call = match tool {
            CREATE => serde_json::from_value(arguments).map(Self::Create),
            READ => serde_json::from_value(arguments).map(Self::Read),
            UPDATE => serde_json::from_value(arguments).map(Self::Update),
            LIST => {
                if arguments.is_null() {
                    Ok(Self::List(ListArgs::default()))
                } else {
                    serde_json::from_value(arguments).map(Self::List)
                }
            }
            REPLY_COMMENT => serde_json::from_value(arguments).map(Self::ReplyComment),
            _ => return Err(format!("There is no tool `{tool}`")),
        };
        call.map_err(|err| err.to_string())
    }
}

const fn default_true() -> bool {
    true
}

/// A tool call for the daemon to answer.
pub(crate) struct Request {
    /// The thread whose agent (or subagent) called: its id, or the id of its session.
    pub(crate) caller: String,
    pub(crate) call: Call,
    pub(crate) reply: oneshot::Sender<Result<String, String>>,
}

/// Takes the artifact tool calls every runtime's agents make.
pub(crate) type Requests = Arc<dyn Fn(Request) + Send + Sync>;

/// Offers both thread tools and artifact tools to a Nanocode runtime's agents.
pub(crate) struct ArmadaTools {
    pub(crate) threads: threads::ThreadTools,
    pub(crate) artifacts: Requests,
}

impl DynamicToolProvider for ArmadaTools {
    fn direct_tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut all = self.threads.direct_tools();
        all.extend(TOOLS.map(|name| {
            Arc::new(ArtifactTool {
                name,
                requests: Arc::clone(&self.artifacts),
            }) as Arc<dyn Tool>
        }));
        all
    }
}

struct ArtifactTool {
    name: &'static str,
    requests: Requests,
}

/// Tool descriptions and JSON schemas shared by Nanocode (`DynamicToolProvider`) and MCP.
pub(crate) fn describe_tool(name: &str) -> (&'static str, Value) {
    let artifact_id = json!({
        "type": "string",
        "description": "The artifact's UUIDv7 id, from create_artifact, list_artifacts, or an `(artifact:<id>)` reference."
    });
    match name {
        CREATE => (
            "Creates a Markdown artifact bound to this thread (plans, specs, checklists, \
             investigations). Omit `path` for a global artifact that keeps git status clean; \
             pass a workspace-relative `.md` `path` when the user wants a repo-backed/synced \
             file. To attach an existing repo file without overwriting it, pass `path` with \
             `attach: true` (or omit `content`). Returns the artifact id and revision.",
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "minLength": 1},
                    "content": {"type": "string", "description": "Initial Markdown body (omit to attach an existing repo file)."},
                    "path": {"type": "string", "description": "Optional workspace-relative `.md`/`.markdown`/`.mdx` path for a repo-backed artifact."},
                    "attach": {"type": "boolean", "description": "Attach to an existing repo file at `path` without overwriting it."}
                },
                "required": ["title"],
                "additionalProperties": false
            }),
        ),
        READ => (
            "Reads an Armada Markdown artifact by `artifact_id` or workspace-relative `path`: \
             its revision, storage location, task counts, Markdown body (up to 64 KiB per call; \
             pass `offset` to paginate larger documents), and (by default) open review comments \
             that have been sent to the agent.",
            json!({
                "type": "object",
                "properties": {
                    "artifact_id": artifact_id,
                    "path": {"type": "string", "description": "Workspace-relative path of a repo-backed artifact (alternative to `artifact_id`)."},
                    "include_comments": {"type": "boolean", "description": "Include unresolved sent comment threads (default true)."},
                    "offset": {"type": "integer", "minimum": 0, "description": "Byte offset into the Markdown body for paginating documents larger than 32 KiB (default 0)."}
                },
                "additionalProperties": false
            }),
        ),
        UPDATE => (
            "Updates an artifact's title and/or Markdown body, guarded by `base_revision` so \
             concurrent user edits or toggled checkboxes are never silently overwritten. Prefer \
             targeted `edits` (`old_text`/`new_text`) over full `content` replacement on large \
             documents. If `base_revision` is stale, returns the latest revision and content.",
            json!({
                "type": "object",
                "properties": {
                    "artifact_id": artifact_id,
                    "base_revision": {"type": "integer", "minimum": 1, "description": "The revision last read or returned by create_artifact/update_artifact."},
                    "title": {"type": "string", "minLength": 1},
                    "content": {"type": "string", "description": "Full replacement Markdown body (mutually exclusive with `edits`)."},
                    "edits": {
                        "type": "array",
                        "description": "Targeted search-and-replace edits applied in order; each `old_text` must match once.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string", "minLength": 1},
                                "new_text": {"type": "string"}
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["artifact_id", "base_revision"],
                "additionalProperties": false
            }),
        ),
        LIST => (
            "Lists Markdown artifacts in this thread, this workspace (default), or across all \
             workspaces, with their id, title, storage, revision, task progress, and open \
             comment count.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["thread", "workspace", "all"],
                        "description": "Which artifacts to list (default `workspace`)."
                    }
                },
                "additionalProperties": false
            }),
        ),
        _ => (
            "Replies to a comment thread on an Armada Markdown artifact, and optionally marks it \
             resolved once addressed.",
            json!({
                "type": "object",
                "properties": {
                    "artifact_id": artifact_id,
                    "comment_id": {"type": "string", "description": "The comment thread id from read_artifact or the user's review prompt."},
                    "body": {"type": "string", "minLength": 1},
                    "resolve": {"type": "boolean", "description": "Mark the comment thread resolved after replying (default false)."}
                },
                "required": ["artifact_id", "comment_id", "body"],
                "additionalProperties": false
            }),
        ),
    }
}

impl Tool for ArtifactTool {
    fn definition(&self) -> ToolDefinition {
        let (description, parameters) = describe_tool(self.name);
        ToolDefinition::function(self.name, description, parameters)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        matches!(self.name, READ | LIST)
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let caller = context.root_session_id().to_owned();
        Box::pin(async move {
            let arguments = match self.name {
                LIST => match input.decode_json() {
                    Ok(v) => Ok(v),
                    Err(_) => Ok(Value::Null),
                },
                _ => input.decode_json().map_err(|err| err.to_string()),
            };
            let call = arguments.and_then(|arguments| Call::parse(self.name, arguments));
            let answer = match call {
                Ok(call) => {
                    let (reply, answer) = oneshot::channel();
                    (self.requests)(Request {
                        caller,
                        call,
                        reply,
                    });
                    answer
                        .await
                        .unwrap_or_else(|_| Err(threads::STOPPING.to_owned()))
                }
                Err(err) => Err(err),
            };
            Ok(match answer {
                Ok(text) => ToolOutput::text(text),
                Err(err) => ToolOutput::error(err),
            })
        })
    }
}

/// Applies targeted search-and-replace `edits` sequentially; each `old_text` must match once.
pub(crate) fn apply_edits(original: &str, edits: &[TextEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("`edits` cannot be empty".into());
    }
    let mut body = original.to_owned();
    for (idx, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(format!("edit #{}: `old_text` cannot be empty", idx + 1));
        }
        let Some(pos) = body.find(&edit.old_text) else {
            return Err(format!(
                "edit #{}: `old_text` not found in artifact",
                idx + 1
            ));
        };
        // Check from the next character boundary so overlapping matches (e.g. "aa" in "aaa")
        // are rejected as ambiguous too.
        let after_first = pos + body[pos..].chars().next().map_or(1, char::len_utf8);
        if body
            .get(after_first..)
            .is_some_and(|rest| rest.contains(&edit.old_text))
        {
            return Err(format!(
                "edit #{}: `old_text` matched multiple times; include more surrounding context",
                idx + 1
            ));
        }
        body.replace_range(pos..(pos + edit.old_text.len()), &edit.new_text);
        if body.len() > MAX_ARTIFACT_BYTES {
            let kib = MAX_ARTIFACT_BYTES / 1024;
            return Err(format!("Artifact body exceeds {kib} KiB"));
        }
    }
    Ok(body)
}

/// Formats the success reply of `create_artifact` (starts with `Created artifact <id>` so
/// [`created_artifact_id`] can backfill `ToolPart.artifact_id` deterministically).
pub(crate) fn format_created(snapshot: &ArtifactSnapshot) -> String {
    let s = &snapshot.summary;
    format!(
        "Created artifact {} \"{}\" (rev {}, {}, {} tasks).",
        s.id,
        s.title,
        s.revision,
        describe_storage(&s.storage),
        format_tasks(s),
    )
}

/// Extracts the artifact UUIDv7 from a `create_artifact` tool output for `ToolPart.artifact_id`
/// backfill (works across Nanocode, ACP, and replay).
pub(crate) fn created_artifact_id(output: &str) -> Option<String> {
    let rest = output.trim_start().strip_prefix("Created artifact ")?;
    let id = rest.split_whitespace().next()?;
    is_id(id).then(|| id.to_owned())
}

/// Formats `read_artifact` output starting at byte `offset` (up to `READ_LIMIT` bytes), omitting
/// unsent user drafts so agents never act on or hide private comments the user hasn't sent yet.
pub(crate) fn format_read(
    snapshot: &ArtifactSnapshot,
    include_comments: bool,
    offset: usize,
) -> String {
    let s = &snapshot.summary;
    let total_len = snapshot.content.len();
    let mut start = offset.min(total_len);
    while start > 0 && !snapshot.content.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = start.saturating_add(READ_LIMIT).min(total_len);
    while end > start && !snapshot.content.is_char_boundary(end) {
        end -= 1;
    }

    let mut out = format!(
        "Artifact \"{}\" ({}), rev {}, {}, tasks: {}",
        s.title,
        s.id,
        s.revision,
        describe_storage(&s.storage),
        format_tasks(s),
    );
    if snapshot.missing_on_disk {
        out.push_str(" [MISSING ON DISK — showing cached copy]");
    }
    let _ = writeln!(out, ".\n");

    out.push_str(&snapshot.content[start..end]);
    if start > 0 || end < total_len {
        let _ = write!(out, "\n\n[showing bytes {start}..{end} of {total_len}");
        if end < total_len {
            let _ = write!(
                out,
                "; call read_artifact with offset={end} to read more — do not replace full \
                 `content` before reading the entire artifact"
            );
        }
        out.push(']');
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }

    // Render comments only on the first page (`offset == 0`) and cap their total size so
    // large comment histories don't push body text past harness tool-output limits.
    if include_comments && start == 0 {
        // Only show open threads that contain at least one non-unsent message.
        let visible: Vec<_> = snapshot
            .comments
            .iter()
            .filter(|c| !c.resolved)
            .filter_map(|c| {
                let msgs: Vec<_> = c.messages.iter().filter(|m| !m.is_unsent()).collect();
                (!msgs.is_empty()).then_some((c, msgs))
            })
            .collect();
        if !visible.is_empty() {
            let total_threads = visible.len();
            let mut comment_buf = format!("\nOpen comments ({total_threads}):\n");
            for (shown, (thread, msgs)) in visible.into_iter().enumerate() {
                if shown >= MAX_READ_COMMENTS || comment_buf.len() >= MAX_READ_COMMENTS_BYTES {
                    let omitted = total_threads - shown;
                    let _ = writeln!(
                        comment_buf,
                        "\n[{omitted} additional open comment thread(s) omitted]"
                    );
                    break;
                }
                let _ = write!(comment_buf, "\n- [comment:{}]", thread.id);
                match &thread.anchor {
                    CommentAnchor::Document => comment_buf.push_str(" (Document comment)"),
                    CommentAnchor::Quote {
                        display_quote,
                        detached,
                        ..
                    } => {
                        let snippet: String = display_quote.trim().chars().take(120).collect();
                        let tag = if *detached { " [detached]" } else { "" };
                        let _ = write!(comment_buf, " On \"{snippet}\"{tag}");
                    }
                }
                comment_buf.push('\n');
                for msg in msgs {
                    let who = match &msg.author {
                        CommentAuthor::User => "User",
                        CommentAuthor::Agent { .. } => "Agent",
                    };
                    let _ = writeln!(
                        comment_buf,
                        "  - [msg:{}] {who}: {}",
                        msg.id,
                        msg.body.trim()
                    );
                }
            }
            out.push_str(&comment_buf);
        }
    }
    out
}

/// Formats `update_artifact` success reply.
pub(crate) fn format_updated(snapshot: &ArtifactSnapshot) -> String {
    let s = &snapshot.summary;
    format!(
        "Updated artifact {} \"{}\" to rev {} ({}, tasks: {}).",
        s.id,
        s.title,
        s.revision,
        describe_storage(&s.storage),
        format_tasks(s),
    )
}

/// Formats a stale-revision conflict error so the agent sees the latest revision and content.
pub(crate) fn format_conflict(snapshot: &ArtifactSnapshot, message: &str) -> String {
    format!(
        "Conflict: {message}. Re-read and merge with the latest content below before retrying \
         with base_revision={}.\n\n{}",
        snapshot.summary.revision,
        format_read(snapshot, true, 0),
    )
}

/// Formats `list_artifacts` grouped by ownership and workspace.
pub(crate) fn format_list(
    own_thread: &str,
    own_workspace: &str,
    scope: ListScope,
    artifacts: &[ArtifactSummary],
) -> String {
    let mut in_thread = String::new();
    let mut in_workspace = String::new();
    let mut elsewhere = String::new();

    for a in artifacts {
        let same_thread = a.thread_id.as_deref() == Some(own_thread);
        let same_ws = a.workspace == own_workspace;
        match scope {
            ListScope::Thread if !same_thread => continue,
            ListScope::Workspace if !same_ws => continue,
            _ => {}
        }
        let line = format!(
            "- {} \"{}\" (rev {}, {}, tasks: {}, {} open comments)\n",
            a.id,
            a.title,
            a.revision,
            describe_storage(&a.storage),
            format_tasks(a),
            a.open_comments,
        );
        if same_thread {
            in_thread.push_str(&line);
        } else if same_ws {
            in_workspace.push_str(&line);
        } else {
            let _ = writeln!(
                elsewhere,
                "- {} \"{}\" [workspace: {}] (rev {}, {}, tasks: {}, {} open comments)",
                a.id,
                a.title,
                workspace_name(&a.workspace),
                a.revision,
                describe_storage(&a.storage),
                format_tasks(a),
                a.open_comments,
            );
        }
    }

    let mut out = String::new();
    if !in_thread.is_empty() {
        let _ = write!(out, "Artifacts in this thread:\n{in_thread}");
    }
    if !in_workspace.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let _ = write!(
            out,
            "Other artifacts in this workspace ({}):\n{in_workspace}",
            workspace_name(own_workspace)
        );
    }
    if !elsewhere.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let _ = write!(out, "Artifacts in other workspaces:\n{elsewhere}");
    }
    if out.is_empty() {
        out.push_str("No artifacts found.");
    }
    out
}

/// Builds a compact passive developer notice when artifacts previously seen by a thread changed
/// before its next turn. Returns `None` when nothing changed.
pub(crate) fn revision_notice(changed: &[(ArtifactSummary, u64)]) -> Option<String> {
    if changed.is_empty() {
        return None;
    }
    let mut out = format!(
        "{NOTICE_PREFIX}Artifacts you previously read or edited changed since your last turn \
         (user edits, toggled tasks, or external file changes). Call `read_artifact` before \
         editing them:\n"
    );
    for (summary, prev_rev) in changed {
        let _ = writeln!(
            out,
            "- {} \"{}\" (rev {prev_rev} -> {}, {}, tasks: {}, {} open comments)",
            summary.id,
            summary.title,
            summary.revision,
            describe_storage(&summary.storage),
            format_tasks(summary),
            summary.open_comments,
        );
    }
    Some(out)
}

fn describe_storage(storage: &ArtifactStorage) -> String {
    match storage {
        ArtifactStorage::Global => "global".to_owned(),
        ArtifactStorage::Repo { path } => format!("repo: {path}"),
    }
}

fn format_tasks(s: &ArtifactSummary) -> String {
    if s.tasks.total == 0 {
        "none".to_owned()
    } else if s.tasks.active > 0 {
        format!("{}/{} done, {} active", s.tasks.done, s.tasks.total, s.tasks.active)
    } else {
        format!("{}/{} done", s.tasks.done, s.tasks.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::{TaskCounts, new_id};

    #[test]
    fn apply_edits_replaces_unique_matches_and_rejects_ambiguous_or_missing() {
        let body = "# Plan\n\n- [ ] Step 1\n- [ ] Step 2\n";
        let edited = apply_edits(
            body,
            &[
                TextEdit {
                    old_text: "- [ ] Step 1".into(),
                    new_text: "- [x] Step 1".into(),
                },
                TextEdit {
                    old_text: "Step 2".into(),
                    new_text: "Step 2 (done)".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(edited, "# Plan\n\n- [x] Step 1\n- [ ] Step 2 (done)\n");

        // Ambiguous match (including overlapping "aa" in "aaa") fails cleanly.
        assert!(
            apply_edits(
                body,
                &[TextEdit {
                    old_text: "- [ ]".into(),
                    new_text: "- [x]".into(),
                }]
            )
            .unwrap_err()
            .contains("matched multiple times")
        );
        assert!(
            apply_edits(
                "aaa",
                &[TextEdit {
                    old_text: "aa".into(),
                    new_text: "b".into(),
                }]
            )
            .unwrap_err()
            .contains("matched multiple times")
        );

        // Missing match fails cleanly.
        assert!(
            apply_edits(
                body,
                &[TextEdit {
                    old_text: "nope".into(),
                    new_text: "yes".into(),
                }]
            )
            .unwrap_err()
            .contains("not found")
        );
    }

    #[test]
    fn created_artifact_id_parses_uuidv7_from_create_output() {
        let id = new_id();
        let snap = ArtifactSnapshot {
            summary: ArtifactSummary {
                id: id.clone(),
                thread_id: Some(new_id()),
                workspace: "/w".into(),
                title: "Plan".into(),
                storage: ArtifactStorage::Global,
                revision: 1,
                tasks: TaskCounts::default(),
                open_comments: 0,
                unsent_messages: 0,
                queued_messages: 0,
                shared: false,
                updated_at: 0,
            },
            content: "# Plan\n".into(),
            missing_on_disk: false,
            comments: Vec::new(),
            share_url: None,
            share_error: None,
            share_include_comments: false,
        };
        let out = format_created(&snap);
        assert_eq!(created_artifact_id(&out), Some(id));
        assert_eq!(created_artifact_id("Created artifact not-a-uuid"), None);
    }

    #[test]
    fn call_parser_decodes_all_five_tools_and_rejects_unknown_fields() {
        assert!(matches!(
            Call::parse(LIST, Value::Null).unwrap(),
            Call::List(ListArgs {
                scope: ListScope::Workspace
            })
        ));
        assert!(matches!(
            Call::parse(CREATE, json!({"title": "Spec", "path": "plans/S.md"})).unwrap(),
            Call::Create(CreateArgs {
                title,
                content: None,
                path: Some(_),
                attach: false
            }) if title == "Spec"
        ));
        assert!(matches!(
            Call::parse(READ, json!({"artifact_id": "id-1", "offset": 128})).unwrap(),
            Call::Read(ReadArgs {
                artifact_id: Some(_),
                path: None,
                include_comments: true,
                offset: 128
            })
        ));
        assert!(matches!(
            Call::parse(
                REPLY_COMMENT,
                json!({"artifact_id": "a", "comment_id": "c", "body": "Fixed", "resolve": true})
            )
            .unwrap(),
            Call::ReplyComment(ReplyArgs { resolve: true, .. })
        ));
        // Unknown fields are rejected cleanly.
        assert!(Call::parse(READ, json!({"artifact_id": "id-1", "bogus": true})).is_err());
        assert!(Call::parse(LIST, json!({"scope": "workspace", "extra": 1})).is_err());
    }

    #[test]
    fn format_read_paginates_large_bodies_and_hides_unsent_comments() {
        use armada_proto::{CommentMessage, CommentThread};
        let big = "a".repeat(READ_LIMIT + 500);
        let snap = ArtifactSnapshot {
            summary: ArtifactSummary {
                id: new_id(),
                thread_id: Some(new_id()),
                workspace: "/w".into(),
                title: "Big".into(),
                storage: ArtifactStorage::Global,
                revision: 1,
                tasks: TaskCounts::default(),
                open_comments: 1,
                unsent_messages: 1,
                queued_messages: 0,
                shared: false,
                updated_at: 0,
            },
            content: big,
            missing_on_disk: false,
            comments: vec![CommentThread {
                id: new_id(),
                anchor: CommentAnchor::Document,
                messages: vec![
                    CommentMessage {
                        id: new_id(),
                        author: CommentAuthor::User,
                        body: "Sent question".into(),
                        created_at: 1,
                        dispatched_at: Some(2),
                    },
                    CommentMessage {
                        id: new_id(),
                        author: CommentAuthor::User,
                        body: "Private unsent draft".into(),
                        created_at: 3,
                        dispatched_at: None,
                    },
                ],
                resolved: false,
                created_at: 1,
            }],
            share_url: None,
            share_error: None,
            share_include_comments: false,
        };
        let page1 = format_read(&snap, true, 0);
        assert!(page1.contains(&format!("offset={READ_LIMIT}")));
        assert!(page1.contains("Sent question"));
        assert!(!page1.contains("Private unsent draft"));

        // Page 2 omits comments even when include_comments is true.
        let page2 = format_read(&snap, true, READ_LIMIT);
        assert!(page2.contains(&format!("showing bytes {READ_LIMIT}..")));
        assert!(!page2.contains("call read_artifact with offset="));
        assert!(!page2.contains("Sent question"));
    }
}
