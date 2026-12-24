//! Assistant turns rendered from their structured parts, in the order they happened: text as
//! Markdown, each tool call as a compact row, thoughts as a "Thought" row, and failures as cards.
//! While its turn runs a message shows them all, unless the user hid its steps (the thoughts and
//! tool calls); afterwards everything but the answer folds.
//! One lane at the end is the live status line while streaming and the footer afterwards.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use armada_proto::{
    ArtifactStorage, ArtifactSummary, ChatMessage, MessagePart, ToolKind, ToolPart, ToolState,
    TurnSpeed,
};
use rune::{Color, El, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Collapsible, ControlSize, CopyButton, Kit,
    Markdown, MarkdownStyle, Spinner,
};

use crate::AppState;
use crate::diagrams::{self, DiagramRoom};
use crate::glyph;
use crate::images::ReplyImages;
use std::path::Path;

/// Row height of tool calls, thoughts and the status lane.
const ROW_H: f32 = 28.0;
/// Height cap of an opened output block before it scrolls.
const OUTPUT_MAX_H: f32 = 240.0;

/// A cheap stand-in for a message in memo versions: parts only grow or change state, so their
/// lengths and states tell every revision apart without hashing the text.
pub(crate) fn fingerprint(msg: &ChatMessage) -> u64 {
    let mut h = DefaultHasher::new();
    (
        msg.content.len(),
        msg.streaming,
        msg.duration_ms,
        msg.speed,
        msg.interrupted,
        msg.changes,
    )
        .hash(&mut h);
    for part in &msg.parts {
        match part {
            MessagePart::Text { text } => (0u8, text.len()).hash(&mut h),
            MessagePart::Reasoning { text } => (1u8, text.len()).hash(&mut h),
            MessagePart::Error { message } => (2u8, message.len()).hash(&mut h),
            MessagePart::Tool(t) => (
                3u8,
                t.state as u8,
                t.title.len(),
                t.subject.len(),
                t.artifact_id.as_deref(),
                t.output.as_ref().map(String::len),
                t.duration_ms,
            )
                .hash(&mut h),
        }
    }
    h.finish()
}

/// A cheap version hash of any live artifact metadata referenced by `msg`'s `ToolKind::Artifact`
/// parts, so inline artifact cards update live when titles, tasks, or comments change without
/// forcing unrelated messages to rebuild.
pub(crate) fn artifact_card_version(
    msg: &ChatMessage,
    artifacts: &[ArtifactSummary],
    open_artifact: Option<&str>,
) -> u64 {
    let mut ids = msg.parts.iter().filter_map(|p| match p {
        MessagePart::Tool(t) if t.kind == ToolKind::Artifact => t.artifact_id.as_deref(),
        _ => None,
    });
    let Some(first) = ids.next() else {
        return 0;
    };
    let mut h = DefaultHasher::new();
    for id in std::iter::once(first).chain(ids) {
        id.hash(&mut h);
        (open_artifact == Some(id)).hash(&mut h);
        if let Some(a) = artifacts.iter().find(|a| a.id == id) {
            (
                &a.title,
                a.revision,
                a.tasks.done,
                a.tasks.active,
                a.tasks.total,
                a.open_comments,
                a.unsent_messages,
                &a.storage,
            )
                .hash(&mut h);
        }
    }
    h.finish()
}

/// The room a running turn's status line needs to tell its speed too.
pub(crate) const LIVE_SPEED_MIN_W: f32 = 540.0;

/// How the transcript shows turns, beyond each message's own opened parts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct View {
    pub(crate) steps: Steps,
    /// The time now, in Unix seconds, for a running turn's duration.
    pub(crate) now: u64,
    /// Whether a running turn's status line has room for its speed.
    pub(crate) live_speed: bool,
    /// Which code/diff block in this message currently shows its copied checkmark, if any.
    pub(crate) copied_code: Option<u64>,
}

/// Whether `part` is a step on the way to the answer: a thought or a tool call.
pub(crate) fn is_step(part: &MessagePart) -> bool {
    matches!(part, MessagePart::Reasoning { .. } | MessagePart::Tool(_))
}

/// How a message shows its steps (see [`is_step`]) and the text between them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Steps {
    /// The turn runs: they show in order, but the user may hide the steps, which leaves the
    /// text. `count` is the whole turn's steps, which a steer splits over several messages.
    Live { count: usize, hidden: bool },
    /// The turn is over: they fold into one line, text and all, which the user may open.
    Settled { open: bool },
}

/// The body under an assistant message's header: `open` holds the indices of opened parts and
/// `model` labels the footer.
pub(crate) fn assistant_body(
    msg: &ChatMessage,
    open: Option<&BTreeSet<usize>>,
    model: &str,
    view: View,
    reply: &Reply,
    k: &Kit,
) -> El {
    let is_open = |i: usize| open.is_some_and(|o| o.contains(&i));
    let mut body = col().w_full().gap(4.0);
    if msg.parts.is_empty() && !msg.content.is_empty() {
        body = body.child(answer(
            &msg.content,
            msg.streaming,
            &msg.id,
            0,
            view.copied_code,
            reply,
            k,
        ));
    }
    let open = match view.steps {
        Steps::Live { count, hidden } => {
            for (i, part) in msg.parts.iter().enumerate() {
                if !(hidden && is_step(part)) {
                    body = body.children(part_view(
                        msg,
                        i,
                        part,
                        is_open(i),
                        view.copied_code,
                        reply,
                        k,
                    ));
                }
            }
            body = body.children(msg.waiting().map(|call| approval_card(msg, call, k)));
            // A steer ended this part of the turn, which goes on in a later message.
            if !msg.streaming {
                return body;
            }
            let elapsed = msg.sent_at.map(|at| view.now.saturating_sub(at));
            let speed = msg.speed.filter(|_| view.live_speed);
            return body.child(status_line(msg, elapsed, speed, (count, hidden), k));
        }
        Steps::Settled { open } => open,
    };
    // Everything up to the last reasoning or tool part is intermediate work; the text after it
    // is the answer. Turn-level errors always stay outside the steps block.
    let answer_from = msg.parts.iter().rposition(is_step).map_or(0, |i| i + 1);
    let (steps, rest) = msg.parts.split_at(answer_from);
    let step_count = steps
        .iter()
        .filter(|p| matches!(p, MessagePart::Tool(_)))
        .count();
    if answer_from > 0 {
        let mut rail = col().w_full().gap(2.0);
        for (i, part) in steps.iter().enumerate() {
            if !matches!(part, MessagePart::Error { .. }) {
                rail = rail.children(part_view(
                    msg,
                    i,
                    part,
                    is_open(i),
                    view.copied_code,
                    reply,
                    k,
                ));
            }
        }
        let title = steps_label(steps, step_count, k);
        let mut block = disclosure(&msg.id, STEPS, open, "Steps".into(), title, k);
        if open {
            block = block.child(
                row()
                    .w_full()
                    .gap(11.0)
                    .pl(6.0)
                    .child(el().w(1.0).h_full().fill(k.c.border_weak))
                    .child(rail.shrink().min_w(0.0)),
            );
        }
        body = body.child(block.build(k));
    }
    let errors = steps
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p, MessagePart::Error { .. }));
    let answer = rest.iter().enumerate().map(|(j, p)| (answer_from + j, p));
    for (i, part) in errors.chain(answer) {
        body = body.children(part_view(
            msg,
            i,
            part,
            is_open(i),
            view.copied_code,
            reply,
            k,
        ));
    }
    // Surface clickable inline cards for artifacts created or updated during this turn so they
    // stay one click away even after steps fold into "Used N tools".
    let mut seen_artifacts = Vec::new();
    for part in steps {
        if let MessagePart::Tool(t) = part
            && t.kind == ToolKind::Artifact
            && matches!(t.tool.as_str(), "create_artifact" | "update_artifact")
            && let Some(aid) = t.artifact_id.as_deref()
            && !seen_artifacts.contains(&aid)
        {
            seen_artifacts.push(aid);
            body = body.child(artifact_inline_card(aid, &t.subject, reply, k));
        }
    }
    body.child(footer(msg, model, k))
}

/// Asks the user to allow or decline tool call `call`, showing all of what it would do.
fn approval_card(msg: &ChatMessage, call: &ToolPart, k: &Kit) -> El {
    let c = &k.c;
    let agent = msg.harness.map_or("The agent", |harness| harness.label());
    let (asks, subject) = match call.kind {
        ToolKind::Shell => ("run a command", ""),
        ToolKind::Edit => ("edit", call.subject.as_str()),
        ToolKind::Read | ToolKind::Search => ("read", call.subject.as_str()),
        ToolKind::Fetch => ("fetch", call.subject.as_str()),
        _ => ("use", call.title.as_str()),
    };
    let lines = call.approval.as_deref().map(|all| all.lines().count());
    let lines = lines.filter(|&n| n > 10);
    let answer = |label: &str, variant, allow| {
        let call_id = call.call_id.clone();
        Button::new(label)
            .control_size(ControlSize::Small)
            .variant(variant)
            .on_press(move |s: &mut AppState| s.respond_permission(&call_id, allow))
            .build(k)
            .key(format!("{label}-{}", call.call_id))
    };
    col()
        .key(format!("approval-{}", call.call_id))
        .role("group")
        .label("Approval")
        .w_full()
        .my(4.0)
        .px(12.0)
        .pt(4.0)
        .pb(10.0)
        .gap(4.0)
        .radius(k.radius.md)
        .border(1.0, c.warning.border)
        .child(row().w_full().h(ROW_H).center_y().child(label(
            &format!("{agent} asks to {asks}"),
            subject,
            true,
            // The box scrolls: there may be more than it shows.
            lines.map(|n| faint(format!("{n} lines"), k)),
            k,
        )))
        .children(
            call.approval
                .as_deref()
                .map(|all| output_frame(mono(all, c.text_base, k), k)),
        )
        .child(
            row()
                .gap(8.0)
                .child(answer("Allow", ButtonVariant::Contrast, true))
                .child(answer("Decline", ButtonVariant::Neutral, false)),
        )
}

/// The open-state index of the steps block itself.
pub(crate) const STEPS: usize = usize::MAX;

/// "Used 6 tools", or "Used 6 tools · 1 failed" when any of them failed or was declined.
fn steps_label(steps: &[MessagePart], count: usize, k: &Kit) -> El {
    let of = |state| {
        let ended = |p: &&MessagePart| matches!(p, MessagePart::Tool(t) if t.state == state);
        steps.iter().filter(ended).count()
    };
    let (failed, declined) = (of(ToolState::Failed), of(ToolState::Declined));
    let noun = if count == 1 { "tool" } else { "tools" };
    let title = if count == 0 {
        "Thought".to_owned()
    } else {
        format!("Used {count} {noun}")
    };
    row()
        .gap(6.0)
        .center_y()
        .child(text(title).font(k.ty.ui).color(k.c.text_weak))
        .children((failed > 0).then(|| {
            text(format!("· {failed} failed"))
                .font(k.ty.ui)
                .color(k.c.danger.fg)
        }))
        .children((declined > 0).then(|| faint(format!("· {declined} declined"), k)))
}

/// One part of a turn, or `None` for empty text.
fn part_view(
    msg: &ChatMessage,
    i: usize,
    part: &MessagePart,
    open: bool,
    copied_code: Option<u64>,
    reply: &Reply,
    k: &Kit,
) -> Option<El> {
    let last = i + 1 == msg.parts.len();
    Some(match part {
        MessagePart::Text { text } if text.trim().is_empty() => return None,
        MessagePart::Text { text } => {
            answer(text, msg.streaming && last, &msg.id, i, copied_code, reply, k)
        }
        MessagePart::Reasoning { text } if text.trim().is_empty() => return None,
        MessagePart::Reasoning { text } => {
            let streaming = msg.streaming && last;
            let mark = if streaming {
                Spinner::new().size(12.0).build(k)
            } else {
                icon(glyph::THOUGHT, 14.0).color(k.c.icon_faint)
            };
            let title = marked_with(Some(mark), label("Thought", "", false, None, k));
            let mut row = disclosure(&msg.id, i, open, "Thought".into(), title, k);
            if open {
                row = row.child(
                    muted_markdown(text, streaming, &msg.id, i, copied_code, k)
                        .pl(22.0)
                        .pb(8.0),
                );
            }
            row.build(k)
        }
        MessagePart::Tool(t) => tool_row(&msg.id, i, t, open, copied_code, k),
        MessagePart::Error { message } => error_card("Error", "", message, k),
    })
}

/// What a reply's Markdown needs from its thread: the pictures it shows, the workspace
/// its relative file names are in, and live artifact summaries for inline artifact cards.
pub(crate) struct Reply<'a> {
    pub(crate) images: ReplyImages,
    pub(crate) workspace: Option<Rc<Path>>,
    /// How wide its diagrams may be.
    pub(crate) room: DiagramRoom,
    pub(crate) artifacts: &'a [ArtifactSummary],
    pub(crate) open_artifact: Option<&'a str>,
}

/// The Markdown texts an assistant message shows: its text parts, or its content without parts.
pub(crate) fn answer_texts(msg: &ChatMessage) -> Box<dyn Iterator<Item = &str> + '_> {
    if msg.parts.is_empty() {
        return Box::new(std::iter::once(msg.content.as_str()));
    }
    Box::new(msg.parts.iter().filter_map(|part| match part {
        MessagePart::Text { text } => Some(text.as_str()),
        _ => None,
    }))
}

/// Whether an assistant message shows a Mermaid diagram.
pub(crate) fn has_diagram(msg: &ChatMessage) -> bool {
    answer_texts(msg).any(|text| text.contains("```mermaid") || text.contains("~~~mermaid"))
}

/// Whether a message renders Markdown that may contain inline or display math, so its memo row
/// registers with [`rune_kit::math::collect`] / [`rune_kit::math::version`].
pub(crate) fn has_math(msg: &ChatMessage) -> bool {
    if msg.role == armada_proto::MessageRole::User && msg.from.is_none() {
        return false;
    }
    if msg.parts.is_empty() {
        return rune_kit::math::may_have_math(&msg.content);
    }
    msg.parts.iter().any(|part| match part {
        MessagePart::Text { text } | MessagePart::Reasoning { text } => {
            rune_kit::math::may_have_math(text)
        }
        MessagePart::Tool(t) => t
            .output
            .as_deref()
            .is_some_and(rune_kit::math::may_have_math),
        MessagePart::Error { .. } => false,
    })
}

/// How Markdown links look in Armada: bold primary text with an accent underline.
pub(crate) fn link_look(k: &Kit) -> (rune::Span, rune::LinkPaint) {
    let accent = crate::theme::accent(k);
    let resting = rune::Span::new(0, 0)
        .color(k.c.text_base)
        .weight(600.0)
        .underline(accent.underline);
    let hover = rune::LinkPaint::new()
        .color(k.c.text_base)
        .underline(accent.underline_hover);
    (resting, hover)
}

/// Packs `(part_index, is_diff, block_index)` into a stable per-message code-block id.
fn code_block_id(part_index: usize, is_diff: bool, block_index: usize) -> u64 {
    ((part_index as u64) << 33) | (u64::from(is_diff) << 32) | (block_index as u64)
}

/// Frames a fenced code or diff block with a top-right copy button once its closing fence has
/// arrived.
#[allow(clippy::too_many_arguments)]
fn code_frame(
    card: El,
    index: usize,
    source: &str,
    open: bool,
    is_diff: bool,
    msg_id: &str,
    part_index: usize,
    copied_in_part: Option<u64>,
    k: &Kit,
) -> El {
    let key = if is_diff {
        format!("diff-{index}")
    } else {
        format!("code-{index}")
    };
    let mut holder = col().key(key).w_full().child(card);
    if !open && !source.is_empty() {
        let block_id = code_block_id(part_index, is_diff, index);
        let copied = copied_in_part == Some(block_id);
        let msg_id = msg_id.to_owned();
        let (btn_key, help) = if is_diff {
            ("copy-diff", "Copy diff")
        } else {
            ("copy-code", "Copy code")
        };
        let button = CopyButton::new(source.to_owned())
            .control_size(ControlSize::Small)
            .help(help)
            .copied_help("Copied")
            .copied(copied)
            .on_copy(move |s: &mut AppState, tx: &mut rune::Tx| {
                s.note_code_copied(msg_id.clone(), block_id, tx);
            })
            .build(k)
            .key(btn_key);
        let pinned = el()
            .radius(k.radius.sm)
            .fill(k.c.layer_01.alpha(0.92))
            .pin(None, Some(6.0), Some(6.0), None)
            .child(button);
        holder = holder.child(pinned);
    }
    holder
}

/// Attaches copy buttons to all fenced code and diff blocks in `md`, keeping settled code
/// blocks memoized unless this part's copied confirmation changes.
pub(crate) fn with_code_copy(
    md: Markdown,
    msg_id: &str,
    part_index: usize,
    copied_code: Option<u64>,
    k: &Kit,
) -> Markdown {
    let copied_in_part = copied_code.filter(|&id| (id >> 33) as usize == part_index);
    let key = (k.dark, crate::theme::accent(k).color, copied_in_part);
    let (msg_code, k_code) = (msg_id.to_owned(), k.clone());
    let (msg_diff, k_diff) = (msg_id.to_owned(), k.clone());
    md.code_frame(move |card, c| {
        code_frame(
            card,
            c.index,
            c.source,
            c.open,
            false,
            &msg_code,
            part_index,
            copied_in_part,
            &k_code,
        )
    })
    .code_frame_key(key)
    .diff_frame(move |card, d| {
        code_frame(
            card,
            d.index,
            d.source,
            d.open,
            true,
            &msg_diff,
            part_index,
            copied_in_part,
            &k_diff,
        )
    })
}

/// Answer text. The images it shows (`![…](path)`) are files armadad sends; pressing one
/// opens it. Web images aren't loaded, so they show their alt text. Inline code naming a
/// file that exists (`src/main.rs:42`, as Claude Code cites code) is a link to it.
pub(crate) fn answer(
    src: &str,
    streaming: bool,
    msg_id: &str,
    part_index: usize,
    copied_code: Option<u64>,
    reply: &Reply,
    k: &Kit,
) -> El {
    let workspace = reply.workspace.clone();
    let style = diagrams::markdown_style(k, reply.room);
    let look = link_look(k);
    let mut md = Markdown::new(src)
        .style(style.clone())
        .on_link_tx(open_link)
        .link_style(move |_| Some(look.clone()))
        .code_link(k.c.text_base, move |code| {
            names_file(workspace.as_deref(), code).then(|| code.to_owned())
        });
    md = with_code_copy(md, msg_id, part_index, copied_code, k);
    if src.contains("![") {
        let images = Rc::clone(&reply.images);
        md = md
            .images(move |src| images.get(src).cloned())
            .image_frame(|e, frame| {
                let src = frame.src.to_owned();
                e.on_press(move |s: &mut AppState, tx: &mut rune::Tx| s.open_reply_image(&src, tx))
            });
    }
    if src.contains("mermaid") {
        md = diagrams::framed(md, reply.room, &style, k);
    }
    md.selectable(true).streaming(streaming).build(k).py(4.0)
}

fn muted_markdown(
    src: &str,
    streaming: bool,
    msg_id: &str,
    part_index: usize,
    copied_code: Option<u64>,
    k: &Kit,
) -> El {
    let accent = crate::theme::accent(k);
    let look = link_look(k);
    let style = MarkdownStyle::from_kit(k)
        .text(k.c.text_weak)
        .body_font(k.ty.ui)
        .link(k.c.text_base)
        .link_underline(accent.underline);
    let md = Markdown::new(src)
        .style(style)
        .link_style(move |_| Some(look.clone()))
        .on_link_tx(open_link);
    with_code_copy(md, msg_id, part_index, copied_code, k)
        .selectable(true)
        .streaming(streaming)
        .build(k)
}

/// Whether inline `code` names a file that exists: a path (with a `/` or an extension, maybe
/// a `:line`), absolute or in `workspace`.
pub(crate) fn names_file(workspace: Option<&Path>, code: &str) -> bool {
    let looks_like_path = (code.contains('/') || code.contains('.'))
        && !code.contains("://")
        && !code.chars().any(char::is_whitespace);
    looks_like_path && crate::local_link_path(workspace, code).is_some()
}

/// Opens a link clicked in a reply (see [`AppState::open_link`]).
fn open_link(s: &mut AppState, url: &str, tx: &mut rune::Tx) {
    s.open_link(url, tx);
}

/// A one-line label: muted verb, bright subject (faded when it overflows, monospace when
/// `code`), faint meta.
fn label(verb: &str, subject: &str, code: bool, meta: Option<El>, k: &Kit) -> El {
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    row()
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(text(verb.to_owned()).font(k.ty.ui).color(k.c.text_weak))
        .children((!subject.is_empty()).then(|| {
            text(subject)
                .font(if code { k.ty.mono } else { k.ty.ui })
                .color(k.c.text_base)
                .truncate_fade()
        }))
        .children(meta)
}

fn faint(s: impl Into<String>, k: &Kit) -> El {
    text(s.into()).font(k.ty.ui).color(k.c.text_faint)
}

/// A disclosure row of [`ROW_H`] that toggles part `index` of message `msg_id` open. `a11y`
/// names it for assistive tech; `title` draws it.
pub(crate) fn disclosure(
    msg_id: &str,
    index: usize,
    open: bool,
    a11y: String,
    title: El,
    k: &Kit,
) -> Collapsible {
    let id = msg_id.to_owned();
    Collapsible::new(a11y, open)
        .key(format!("{msg_id}-part-{index}"))
        .control_size(ControlSize::Large)
        .grow_header()
        .arrow_always()
        .arrow_glyph(glyph::DISCLOSE)
        .hover_fill(k.c.surface_hover)
        .title_with(move |_, _| title)
        .on_toggle(move |s: &mut AppState| s.toggle_part(&id, index))
}

/// `title` after a fixed-width status mark: a spinner while running, then a check, a cross
/// or a dash. `None` keeps the slot empty so rows stay aligned.
pub(crate) fn marked(state: Option<ToolState>, title: El, k: &Kit) -> El {
    let mark = state.map(|state| match state {
        ToolState::Waiting => waiting_dot(k),
        ToolState::Running => Spinner::new().size(12.0).build(k),
        ToolState::Completed => icon(glyph::CHECK, 12.0).color(k.c.success.icon),
        ToolState::Failed => icon(glyph::CLOSE, 12.0).color(k.c.danger.icon),
        ToolState::Stopped | ToolState::Declined => icon(glyph::DASH, 12.0).color(k.c.icon_faint),
    });
    marked_with(mark, title)
}

/// Marks what waits for the user.
pub(crate) fn waiting_dot(k: &Kit) -> El {
    let d = k.text_size(7.0);
    el().size(d, d).radius(d / 2.0).fill(k.c.warning.icon)
}

/// `title` after `mark` in the fixed-width status slot.
fn marked_with(mark: Option<El>, title: El) -> El {
    let slot = row().size(14.0, 14.0).center().children(mark);
    row()
        .gap(8.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(slot)
        .child(title)
}

/// What tool call `t` does and how it went, on one line.
fn tool_title(t: &ToolPart, k: &Kit) -> El {
    let meta = match (t.state, t.duration_ms) {
        (ToolState::Waiting, _) => Some(faint("Waiting for you", k)),
        (ToolState::Stopped, _) => Some(faint("Stopped", k)),
        (ToolState::Declined, _) => Some(faint("Declined", k)),
        (ToolState::Completed | ToolState::Failed, Some(ms)) => Some(faint(format_duration(ms), k)),
        _ => None,
    };
    let code = !matches!(
        t.kind,
        ToolKind::Subagent | ToolKind::Thread | ToolKind::Todo | ToolKind::Artifact
    );
    marked(Some(t.state), label(&t.title, &t.subject, code, meta, k), k)
}

/// A tool call without its output.
pub(crate) fn tool_line(t: &ToolPart, k: &Kit) -> El {
    let line = row().w_full().h(ROW_H).center_y().child(tool_title(t, k));
    if t.kind == ToolKind::Artifact
        && let Some(aid) = t.artifact_id.clone()
    {
        return k
            .interactive(line.px(4.0).radius(k.radius.sm))
            .on_press(move |s: &mut AppState| s.open_artifact(&aid))
            .help("Open artifact");
    }
    line
}

/// Compact clickable card rendered directly in the transcript for artifacts created or updated in
/// a turn, showing live title, storage badge, and task progress.
fn artifact_inline_card(id: &str, fallback_title: &str, reply: &Reply, k: &Kit) -> El {
    let c = &k.c;
    let summary = reply.artifacts.iter().find(|a| a.id == id);
    let title = summary.map_or_else(
        || {
            if fallback_title.is_empty() {
                "Artifact".to_owned()
            } else {
                fallback_title.to_owned()
            }
        },
        |a| a.title.clone(),
    );
    let storage = summary.map(|a| match &a.storage {
        ArtifactStorage::Global => "Global".to_owned(),
        ArtifactStorage::Repo { path } => path.clone(),
    });
    let tasks = summary.and_then(|a| crate::doc_viewer::format_task_badge(a.tasks));
    let comments = summary
        .map(|a| a.open_comments)
        .filter(|&n| n > 0)
        .map(|n| if n == 1 { "1 comment".to_owned() } else { format!("{n} comments") });
    let is_open = reply.open_artifact == Some(id);
    let open_id = id.to_owned();

    let mut card = row()
        .key(format!("artifact-card-{id}"))
        .w_full()
        .max_w(480.0)
        .my(4.0)
        .px(12.0)
        .py(9.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.md)
        .fill(if is_open { c.layer_03 } else { c.layer_02 })
        .border(1.0, if is_open { c.border_strong } else { c.border_weak })
        .focusable(true);
    card = k.interactive(card);

    let meta_parts: Vec<String> = [storage, comments].into_iter().flatten().collect();
    let subtitle = (!meta_parts.is_empty()).then(|| meta_parts.join(" · "));

    card.child(
        icon(glyph::FILE, 16.0)
            .color(if is_open { c.text_base } else { c.icon_muted })
            .a11y_hidden(),
    )
    .child(
        col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(1.0)
            .child(
                text(title.clone())
                    .font(k.ty.ui_medium)
                    .color(c.text_base)
                    .truncate()
                    .w_full(),
            )
            .children(subtitle.map(|sub| {
                text(sub)
                    .font(k.ty.text_xsmall)
                    .color(c.text_faint)
                    .truncate()
                    .w_full()
            })),
    )
    .children(tasks.map(|t| Badge::new(t).variant(BadgeVariant::Neutral).build(k)))
    .child(
        text(if is_open { "Open" } else { "View" })
            .font(k.ty.small)
            .color(if is_open { c.text_base } else { c.text_muted }),
    )
    .on_press(move |s: &mut AppState| s.open_artifact(&open_id))
    .label(format!("Open artifact {title}"))
    .help(format!("Open artifact \"{title}\""))
}

fn tool_row(
    msg_id: &str,
    i: usize,
    t: &ToolPart,
    open: bool,
    copied_code: Option<u64>,
    k: &Kit,
) -> El {
    let Some(output) = t.output.as_deref().filter(|o| !o.trim().is_empty()) else {
        return tool_line(t, k);
    };
    let title = tool_title(t, k);
    let a11y = format!("{} {}", t.title, t.subject);
    let mut row = disclosure(msg_id, i, open, a11y, title, k);
    if open {
        row = row.child(match t.kind {
            ToolKind::Shell => console(&t.subject, output, k),
            ToolKind::Thread => {
                output_frame(muted_markdown(output, false, msg_id, i, copied_code, k), k)
            }
            _ => output_block(output, k),
        });
    }
    row.build(k)
}

fn mono(s: &str, color: Color, k: &Kit) -> El {
    text(s.trim_end().to_owned())
        .font(k.ty.mono)
        .color(color)
        .wrap()
        .selectable(true)
}

fn output_frame(content: El, k: &Kit) -> El {
    col()
        .w_full()
        .mt(2.0)
        .mb(6.0)
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .child(
            col()
                .w_full()
                .max_h(OUTPUT_MAX_H)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .px(12.0)
                .py(10.0)
                .gap(6.0)
                .child(content),
        )
}

/// A shell call opened: the command over its output, scrolling together under a height cap.
fn console(command: &str, output: &str, k: &Kit) -> El {
    output_frame(
        col()
            .w_full()
            .gap(6.0)
            .child(mono(&format!("$ {command}"), k.c.text_base, k))
            .child(mono(output, k.c.text_weak, k)),
        k,
    )
}

fn output_block(output: &str, k: &Kit) -> El {
    output_frame(mono(output, k.c.text_weak, k), k)
}

/// A failed tool call or turn error: a "Failed" tag, what it was working on, and the message.
fn error_card(title: &str, subject: &str, message: &str, k: &Kit) -> El {
    let c = &k.c;
    col()
        .w_full()
        .my(2.0)
        .px(12.0)
        .pb(10.0)
        .radius(k.radius.md)
        .fill(c.danger.bg)
        .border(1.0, c.danger.border)
        .child(
            row()
                .w_full()
                .h(ROW_H + 4.0)
                .gap(8.0)
                .center_y()
                .child(Badge::new("Failed").variant(BadgeVariant::Danger).build(k))
                .child(label(title, subject, true, None, k))
                .child(spacer())
                .child(
                    CopyButton::new(message)
                        .control_size(ControlSize::Small)
                        .help("Copy error")
                        .build(k),
                ),
        )
        .child(mono(message, c.text_base, k))
}

/// What a running turn's `reply` says it's doing: what it waits for, or else what its latest
/// part is, as "Thinking…" or "Running commands…".
pub(crate) fn activity(reply: Option<&ChatMessage>) -> &'static str {
    if reply.is_some_and(|reply| reply.waiting().next().is_some()) {
        return "Waiting for your approval";
    }
    match reply.and_then(|reply| reply.parts.last()) {
        None | Some(MessagePart::Reasoning { .. }) => "Thinking…",
        Some(MessagePart::Text { .. }) => "Writing…",
        Some(MessagePart::Tool(t)) if t.state == ToolState::Running => match t.kind {
            ToolKind::Read | ToolKind::Search | ToolKind::Fetch => "Exploring…",
            ToolKind::Edit => "Making edits…",
            ToolKind::Shell => "Running commands…",
            ToolKind::Subagent => "Delegating…",
            ToolKind::Thread => "Checking other threads…",
            ToolKind::Artifact => "Updating artifact…",
            ToolKind::Todo | ToolKind::Other => "Working…",
        },
        Some(_) => "Working…",
    }
}

/// The live status line: what the turn that writes `msg` is doing now, how long it has run
/// (`elapsed`, in seconds) and its `speed` so far. It ends in what shows or hides the turn's
/// `steps`.
fn status_line(
    msg: &ChatMessage,
    elapsed: Option<u64>,
    speed: Option<TurnSpeed>,
    (steps, hidden): (usize, bool),
    k: &Kit,
) -> El {
    let status = activity(Some(msg));
    let waits = msg.waiting().next().is_some();
    let mark = if waits {
        row().size(12.0, 12.0).center().child(waiting_dot(k))
    } else {
        Spinner::new().size(12.0).build(k)
    };
    let mut meta: Vec<String> = elapsed.map(format_elapsed).into_iter().collect();
    meta.extend(speed.into_iter().flat_map(speed_meta));
    row()
        .h(ROW_H)
        .gap(8.0)
        .center_y()
        .child(mark)
        .child(text(status).font(k.ty.ui).color(k.c.text_weak))
        .children((!meta.is_empty()).then(|| with_detail(&meta, speed, None, k)))
        .children((steps > 0).then(|| {
            let noun = if steps == 1 { "step" } else { "steps" };
            let what = if hidden { "Show" } else { "Hide" };
            let what = format!("{what} {steps} {noun} (Ctrl+O)");
            k.interactive(row().h(20.0).px(6.0).center_y().child(faint(&what, k)))
                .key("toggle-steps")
                .role("button")
                .label(what)
                .radius(k.radius.sm)
                .on_press(|s: &mut AppState| s.toggle_latest_steps())
        }))
}

/// The settled lane: copy the answer, then a faint "Model · 12s · 0.8s TTFT · 97 tok/s"
/// ("· Interrupted" when the user stopped it, or how else they ended it).
fn footer(msg: &ChatMessage, model: &str, k: &Kit) -> El {
    let mut meta = vec![model.to_owned()];
    meta.extend(msg.duration_ms.map(format_duration));
    meta.extend(msg.speed.into_iter().flat_map(speed_meta));
    if msg.interrupted {
        meta.push("Interrupted".to_owned());
    } else if let Some(MessagePart::Tool(last)) = msg.parts.last()
        && last.state != ToolState::Completed
        && declined(msg)
    {
        meta.push("Stopped when you declined".to_owned());
    }
    row()
        .h(ROW_H)
        .gap(6.0)
        .center_y()
        .children((!msg.content.is_empty()).then(|| {
            CopyButton::new(msg.content.clone())
                .control_size(ControlSize::Small)
                .help("Copy answer")
                .build(k)
        }))
        .child(with_detail(&meta, msg.speed, msg.duration_ms, k).truncate())
        .children(msg.changes.map(|changes| {
            let whose = if changes.shared {
                "Lines changed during this turn, by other threads in this workspace too"
            } else {
                "Lines changed during this turn"
            };
            row()
                .key("changes")
                .gap(6.0)
                .center_y()
                .help(whose)
                .child(faint("·", k))
                .child(crate::line_changes(changes.lines, k))
        }))
}

/// "0.8s TTFT" and "97 tok/s", as far as they're known.
fn speed_meta(speed: TurnSpeed) -> impl Iterator<Item = String> {
    let first = speed.first_token_ms().map(format_duration);
    let first = first.map(|first| format!("{first} TTFT"));
    let rate = speed.tokens_per_second();
    let rate = rate.map(|rate| format!("{} tok/s", format_rate(rate)));
    first.into_iter().chain(rate)
}

/// `meta`, faint, with [`speed_detail`] on hover.
fn with_detail(meta: &[String], speed: Option<TurnSpeed>, duration_ms: Option<u64>, k: &Kit) -> El {
    let meta = faint(meta.join(" · "), k);
    match speed.and_then(|speed| speed_detail(speed, duration_ms)) {
        Some(detail) => meta.key("speed").help(detail),
        None => meta,
    }
}

/// What a reply's tok/s is made of, and where the rest of its time went:
/// "3 model calls wrote 550 tokens in 5.7s · 42s elsewhere".
fn speed_detail(speed: TurnSpeed, duration_ms: Option<u64>) -> Option<String> {
    speed.tokens_per_second()?;
    let calls = match speed.calls {
        1 => "1 model call".to_owned(),
        n => format!("{n} model calls"),
    };
    let (output, took) = (speed.output, format_duration(speed.model_ms));
    let mut detail = format!("{calls} wrote {output} tokens in {took}");
    if let Some(rest) = duration_ms.and_then(|ms| ms.checked_sub(speed.model_ms)) {
        detail.push_str(&format!(" · {} elsewhere", format_duration(rest)));
    }
    Some(detail)
}

/// Tokens per second: `7.4`, `97`.
fn format_rate(rate: f64) -> String {
    let digits = usize::from(rate < 9.95);
    format!("{rate:.digits$}")
}

/// Whether the user declined one of `msg`'s tool calls.
fn declined(msg: &ChatMessage) -> bool {
    let is =
        |part: &MessagePart| matches!(part, MessagePart::Tool(t) if t.state == ToolState::Declined);
    msg.parts.iter().any(is)
}

/// `850ms`, `4.2s`, `12s`, `1m 05s`.
fn format_duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..10_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        10_000..60_000 => format!("{}s", ms / 1_000),
        _ => format!("{}m {:02}s", ms / 60_000, ms / 1_000 % 60),
    }
}

/// A running turn's time, ticking each second: `0s`, `42s`, `1m 05s`, `1h 02m`.
pub(crate) fn format_elapsed(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3_600, secs / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_compactly() {
        assert_eq!(format_duration(850), "850ms");
        assert_eq!(format_duration(4_200), "4.2s");
        assert_eq!(format_duration(65_000), "1m 05s");
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(65), "1m 05s");
        assert_eq!(format_elapsed(3_720), "1h 02m");
    }

    #[test]
    fn has_math_detects_markdown_messages_and_ignores_plain_user_bubbles() {
        use armada_proto::{MessageRole, ThreadRef};

        let user = ChatMessage::new("u".into(), MessageRole::User, "Solve $x^2 = 4$".into());
        assert!(!has_math(&user), "plain user bubbles render without Markdown");

        let mut received = user.clone();
        received.from = Some(ThreadRef {
            id: "t2".into(),
            title: "Other".into(),
            workspace: None,
        });
        assert!(has_math(&received), "received thread cards render Markdown");

        let plain = ChatMessage::new("a1".into(), MessageRole::Assistant, "No equations.".into());
        assert!(!has_math(&plain));

        let inline = ChatMessage::new("a2".into(), MessageRole::Assistant, "Area $A=\\pi r^2$".into());
        assert!(has_math(&inline));

        let mut reasoning = ChatMessage::new("a3".into(), MessageRole::Assistant, "Done".into());
        reasoning.parts = vec![
            MessagePart::Reasoning {
                text: "Check \\(x + 1\\)".into(),
            },
            MessagePart::Text {
                text: "Done".into(),
            },
        ];
        assert!(has_math(&reasoning));

        let mut fence = ChatMessage::new("a4".into(), MessageRole::Assistant, String::new());
        fence.parts = vec![MessagePart::Text {
            text: "```math\nx^2\n```".into(),
        }];
        assert!(has_math(&fence));
    }

    #[test]
    fn a_replys_speed_reads_compactly() {
        assert_eq!([7.44, 9.96, 96.8].map(format_rate), ["7.4", "10", "97"]);
        let speed = TurnSpeed {
            first_ms: Some(1_200),
            calls: 3,
            output: 550,
            model_ms: 5_700,
            timed_calls: 3,
            waits_ms: 2_400,
        };
        let meta: Vec<_> = speed_meta(speed).collect();
        assert_eq!(meta, ["800ms TTFT", "96 tok/s"]);
        assert_eq!(
            speed_detail(speed, Some(48_200)).unwrap(),
            "3 model calls wrote 550 tokens in 5.7s · 42s elsewhere"
        );
        // Antigravity tells no tokens.
        let first_only = TurnSpeed {
            first_ms: Some(1_200),
            ..Default::default()
        };
        assert_eq!(speed_detail(first_only, Some(48_200)), None);
        assert_eq!(speed_meta(first_only).collect::<Vec<_>>(), ["1.2s TTFT"]);
    }
}
