//! Assistant turns rendered from their structured parts, in the order they happened: text as
//! Markdown, thoughts as muted Markdown, each tool call as a compact row, and failures as cards.
//! While its turn runs a message shows them all; afterwards its steps fold, leaving the answer.
//! One lane at the end is the live status line while streaming and the footer afterwards.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use armada_proto::{ChatMessage, MessagePart, ToolKind, ToolPart, ToolState};
use rune::{Color, El, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Collapsible, ControlSize, CopyButton, Kit,
    Markdown, MarkdownStyle, Spinner, glyphs,
};

use crate::AppState;
use crate::diagrams::{self, DiagramRoom};
use crate::images::ReplyImages;
use crate::theme::glyph;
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
        msg.interrupted,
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
                t.output.as_ref().map(String::len),
                t.duration_ms,
            )
                .hash(&mut h),
        }
    }
    h.finish()
}

/// How the transcript shows turns, beyond each message's own opened parts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct View {
    pub(crate) steps: Steps,
    /// The time now, in Unix seconds, for a running turn's duration.
    pub(crate) now: u64,
}

/// How a message shows its steps: its thoughts, tool calls and the text between them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Steps {
    /// The turn runs: they show in full, unless the user hid its tool calls. `tools` counts
    /// the calls of the whole turn, which a steer splits over several messages.
    Live { tools: usize, hide_tools: bool },
    /// The turn is over: they fold into one line, which the user may open.
    Settled { open: bool },
}

/// The body under an assistant message's header: `toggled` holds the indices of the parts the
/// user opened, or for thoughts, which start open, folded. `model` labels the footer.
pub(crate) fn assistant_body(
    msg: &ChatMessage,
    toggled: Option<&BTreeSet<usize>>,
    model: &str,
    view: View,
    reply: &Reply,
    k: &Kit,
) -> El {
    let is_open = |i: usize| {
        let toggled = toggled.is_some_and(|t| t.contains(&i));
        toggled != matches!(msg.parts.get(i), Some(MessagePart::Reasoning { .. }))
    };
    let mut body = col().w_full().gap(4.0);
    if msg.parts.is_empty() && !msg.content.is_empty() {
        body = body.child(answer(&msg.content, msg.streaming, reply, k));
    }
    let open = match view.steps {
        Steps::Live { tools, hide_tools } => {
            for (i, part) in msg.parts.iter().enumerate() {
                if !(hide_tools && matches!(part, MessagePart::Tool(_))) {
                    body = body.children(part_view(msg, i, part, is_open(i), reply, k));
                }
            }
            body = body.children(msg.waiting().map(|call| approval_card(msg, call, k)));
            // A steer ended this part of the turn, which goes on in a later message.
            if !msg.streaming {
                return body;
            }
            let elapsed = msg.sent_at.map(|at| view.now.saturating_sub(at));
            return body.child(status_line(msg, elapsed, tools, hide_tools, k));
        }
        Steps::Settled { open } => open,
    };
    // Everything up to the last reasoning or tool part is intermediate work; the text after it
    // is the answer. Turn-level errors always stay outside the steps block.
    let answer_from = msg
        .parts
        .iter()
        .rposition(|p| matches!(p, MessagePart::Reasoning { .. } | MessagePart::Tool(_)))
        .map_or(0, |i| i + 1);
    let (steps, rest) = msg.parts.split_at(answer_from);
    let step_count = steps
        .iter()
        .filter(|p| matches!(p, MessagePart::Tool(_)))
        .count();
    if answer_from > 0 {
        let mut rail = col().w_full().gap(2.0);
        for (i, part) in steps.iter().enumerate() {
            if !matches!(part, MessagePart::Error { .. }) {
                rail = rail.children(part_view(msg, i, part, is_open(i), reply, k));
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
        body = body.children(part_view(msg, i, part, is_open(i), reply, k));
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
    reply: &Reply,
    k: &Kit,
) -> Option<El> {
    let last = i + 1 == msg.parts.len();
    Some(match part {
        MessagePart::Text { text } if text.trim().is_empty() => return None,
        MessagePart::Text { text } => answer(text, msg.streaming && last, reply, k),
        MessagePart::Reasoning { text } if text.trim().is_empty() => return None,
        MessagePart::Reasoning { text } => {
            let streaming = msg.streaming && last;
            // A running turn redraws with every delta: its earlier thoughts don't have to.
            rune::memo(
                format!("{}-part-{i}", msg.id),
                (text.len(), open, streaming, k.dark),
                || thought(&msg.id, i, text, open, streaming, k),
            )
        }
        MessagePart::Tool(t) => tool_row(&msg.id, i, t, open, k),
        MessagePart::Error { message } => error_card("Error", "", message, k),
    })
}

/// Thought `i` of message `msg_id`, beside a mark that folds it to its first line.
fn thought(msg_id: &str, i: usize, src: &str, open: bool, streaming: bool, k: &Kit) -> El {
    let id = msg_id.to_owned();
    let toggle = |e: El| {
        k.interactive(e)
            .key("fold")
            .role("button")
            .label("Thought")
            .expanded(open)
            .radius(k.radius.sm)
            .on_press(move |s: &mut AppState| s.toggle_part(&id, i))
    };
    let mark = icon(glyph::THOUGHT, 14.0).color(k.c.icon_faint);
    if !open {
        let first = src.lines().map(|line| line.trim_matches(['*', '#', ' ']));
        let first = first.into_iter().find(|line| !line.is_empty());
        let line = text(first.unwrap_or_default().to_owned())
            .font(k.ty.ui)
            .color(k.c.text_faint)
            .truncate_fade();
        let line = marked_with(Some(mark), line);
        let line = row().w_full().h(ROW_H).center_y().child(line);
        return row().w_full().child(toggle(line));
    }
    row()
        .w_full()
        .gap(8.0)
        .py(4.0)
        .child(toggle(row().size(14.0, 20.0).center().child(mark)))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(muted_markdown(src, streaming, k)),
        )
}

/// What a reply's Markdown needs from its thread: the pictures it shows, and the workspace
/// its relative file names are in.
pub(crate) struct Reply {
    pub(crate) images: ReplyImages,
    pub(crate) workspace: Option<Rc<Path>>,
    /// How wide its diagrams may be.
    pub(crate) room: DiagramRoom,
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

/// How Markdown links look in Armada: bold primary text with a yellow accent underline.
fn link_look(k: &Kit) -> (rune::Span, rune::LinkPaint) {
    let accent = crate::theme::accent(k.dark);
    let resting = rune::Span::new(0, 0)
        .color(k.c.text_base)
        .weight(600.0)
        .underline(accent.underline);
    let hover = rune::LinkPaint::new()
        .color(k.c.text_base)
        .underline(accent.underline_hover);
    (resting, hover)
}

/// Answer text. The images it shows (`![…](path)`) are files armadad sends; pressing one
/// opens it. Web images aren't loaded, so they show their alt text. Inline code naming a
/// file that exists (`src/main.rs:42`, as Claude Code cites code) is a link to it.
pub(crate) fn answer(src: &str, streaming: bool, reply: &Reply, k: &Kit) -> El {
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
        md = diagrams::framed(md, reply.room, &style, k.dark);
    }
    md.selectable(true).streaming(streaming).build(k).py(4.0)
}

fn muted_markdown(src: &str, streaming: bool, k: &Kit) -> El {
    let accent = crate::theme::accent(k.dark);
    let look = link_look(k);
    Markdown::new(src)
        .style(
            MarkdownStyle::from_kit(k)
                .text(k.c.text_weak)
                .body_font(k.ty.ui)
                .link(k.c.text_base)
                .link_underline(accent.underline),
        )
        .link_style(move |_| Some(look.clone()))
        .on_link_tx(open_link)
        .selectable(true)
        .streaming(streaming)
        .build(k)
}

/// Whether inline `code` names a file that exists: a path (with a `/` or an extension, maybe
/// a `:line`), absolute or in `workspace`.
fn names_file(workspace: Option<&Path>, code: &str) -> bool {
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
        ToolState::Completed => icon(&glyphs::CHECK, 12.0).color(k.c.success.icon),
        ToolState::Failed => icon(&glyphs::CLOSE, 12.0).color(k.c.danger.icon),
        ToolState::Stopped | ToolState::Declined => icon(&glyphs::DASH, 12.0).color(k.c.icon_faint),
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
        ToolKind::Subagent | ToolKind::Thread | ToolKind::Todo
    );
    marked(Some(t.state), label(&t.title, &t.subject, code, meta, k), k)
}

/// A tool call without its output.
pub(crate) fn tool_line(t: &ToolPart, k: &Kit) -> El {
    row().w_full().h(ROW_H).center_y().child(tool_title(t, k))
}

fn tool_row(msg_id: &str, i: usize, t: &ToolPart, open: bool, k: &Kit) -> El {
    let Some(output) = t.output.as_deref().filter(|o| !o.trim().is_empty()) else {
        return tool_line(t, k);
    };
    let title = tool_title(t, k);
    let a11y = format!("{} {}", t.title, t.subject);
    let mut row = disclosure(msg_id, i, open, a11y, title, k);
    if open {
        row = row.child(match t.kind {
            ToolKind::Shell => console(&t.subject, output, k),
            ToolKind::Thread => output_frame(muted_markdown(output, false, k), k),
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
            ToolKind::Todo | ToolKind::Other => "Working…",
        },
        Some(_) => "Working…",
    }
}

/// The live status line: what the turn that writes `msg` is doing now, and how long it has
/// run (`elapsed`, in seconds). It ends in what shows or hides the turn's `tools` calls.
fn status_line(msg: &ChatMessage, elapsed: Option<u64>, tools: usize, hidden: bool, k: &Kit) -> El {
    let status = activity(Some(msg));
    let waits = msg.waiting().next().is_some();
    let mark = if waits {
        row().size(12.0, 12.0).center().child(waiting_dot(k))
    } else {
        Spinner::new().size(12.0).build(k)
    };
    row()
        .h(ROW_H)
        .gap(8.0)
        .center_y()
        .child(mark)
        .child(text(status).font(k.ty.ui).color(k.c.text_weak))
        .children(elapsed.map(|secs| faint(format_elapsed(secs), k)))
        .children((tools > 0).then(|| {
            let noun = if tools == 1 { "tool" } else { "tools" };
            let what = if hidden { "Show" } else { "Hide" };
            let what = format!("{what} {tools} {noun}");
            k.interactive(row().h(20.0).px(6.0).center_y().child(faint(&what, k)))
                .key("toggle-tools")
                .role("button")
                .label(what)
                .help("Ctrl+O")
                .radius(k.radius.sm)
                .on_press(|s: &mut AppState| s.toggle_latest_steps())
        }))
}

/// The settled lane: copy the answer, then a faint "Model · 12s" ("· Interrupted" when the
/// user stopped it, or how else they ended it).
fn footer(msg: &ChatMessage, model: &str, k: &Kit) -> El {
    let mut meta = match msg.duration_ms {
        Some(ms) => format!("{model} · {}", format_duration(ms)),
        None => model.to_owned(),
    };
    if msg.interrupted {
        meta.push_str(" · Interrupted");
    } else if let Some(MessagePart::Tool(last)) = msg.parts.last()
        && last.state != ToolState::Completed
        && declined(msg)
    {
        meta.push_str(" · Stopped when you declined");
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
        .child(faint(meta, k))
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
}
