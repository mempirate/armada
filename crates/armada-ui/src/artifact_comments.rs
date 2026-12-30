//! Notion-style inline commenting for Armada Markdown artifacts: O(1) block-path selection
//! mapping via `rune_kit::markdown::Rendered::text_at` + `source_ranges`, floating `Comment`
//! pill, document highlights, responsive margin rail / drawer, and batched (`Comment`) vs
//! immediate (`Send now`).
#![forbid(unsafe_code)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use armada_proto::{ArtifactSnapshot, CommentAnchor, CommentAuthor, CommentThread, SourceSegment};
use rune::{
    Cx, El, Key, KeyEvent, ScrollSpec, TextEdit, TextSelection, Tx, col, el, icon, row, spacer, text,
};
use rune_kit::markdown::{Case, Highlight, Rendered};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    TextArea,
};

use crate::doc_viewer::{ArtifactDoc, DocFocus, OpenDoc, VIEWPORT_KEY};
use crate::{AppState, Mode, glyph, theme};

/// Artifact pane width at or above which comments dock as a right-hand margin rail beside the
/// document column (below this, comments open in a toggleable bottom drawer).
pub(crate) const RAIL_MIN_WIDTH: f32 = 720.0;
/// Width of the right-hand comment margin rail in wide/expanded mode.
pub(crate) const RAIL_WIDTH: f32 = 276.0;
/// Context characters kept on either side of a quoted selection for resilient re-anchoring.
const CONTEXT_CHARS: usize = 32;

/// Prefix of the memoized root element key (`doc-artifact-{id}`) on the artifact's `Markdown`
/// view so `Rendered::text_at` resolves live selection paths against the exact Markdown root.
pub(crate) const MD_ROOT_KEY_PREFIX: &str = "doc-artifact-";
/// Prefix on clickable comment-anchor highlight keys (`comment-anchor-{comment_id}`).
pub(crate) const HIGHLIGHT_KEY_PREFIX: &str = "comment-anchor-";

/// Key of the active new-comment textarea for programmatic focus.
pub(crate) const NEW_COMMENT_INPUT_KEY: &str = "artifact-new-comment-input";

pub(crate) fn reply_input_key(comment_id: &str) -> String {
    format!("artifact-reply-input-{comment_id}")
}

/// Whether the active comment composer is creating a new thread or replying to an existing one.
pub(crate) enum CommentTarget {
    New {
        anchor: CommentAnchor,
        comment_id: String,
    },
    Reply {
        comment_id: String,
    },
}

/// Unified draft composer for both new comments and replies, keeping stable client-chosen IDs
/// across errors, disconnects, and close/reopen so retries never post duplicates.
pub(crate) struct CommentComposer {
    pub(crate) target: CommentTarget,
    pub(crate) message_id: String,
    pub(crate) body: TextEdit,
    pub(crate) sending: bool,
}

impl CommentComposer {
    pub(crate) fn comment_id(&self) -> &str {
        match &self.target {
            CommentTarget::New { comment_id, .. } | CommentTarget::Reply { comment_id } => {
                comment_id
            }
        }
    }

    pub(crate) fn focus_key(&self) -> String {
        match &self.target {
            CommentTarget::New { .. } => NEW_COMMENT_INPUT_KEY.to_owned(),
            CommentTarget::Reply { comment_id } => reply_input_key(comment_id),
        }
    }

    pub(crate) fn anchor(&self) -> Option<&CommentAnchor> {
        match &self.target {
            CommentTarget::New { anchor, .. } => Some(anchor),
            CommentTarget::Reply { .. } => None,
        }
    }
}

/// Finds the path prefix of the rendered `Markdown` root inside `path` for `Rendered::text_at`.
/// Returns `(root, is_explicit_root)`: prefers the live `doc-artifact-{id}` memo root segment
/// ([`MD_ROOT_KEY_PREFIX`]) and falls back to the parent of the first top-level block segment
/// (`vblocks`, `g{n}`, or `b{n}`) for synthetic test paths such as `"doc/b1"`.
fn markdown_root_for_path(path: &str) -> Option<(&str, bool)> {
    let mut offset = 0usize;
    for seg in path.split('/') {
        if seg.starts_with(MD_ROOT_KEY_PREFIX) {
            return Some((&path[..offset + seg.len()], true));
        }
        offset += seg.len() + 1;
    }

    let mut offset = 0usize;
    for seg in path.split('/') {
        let is_top = seg == "vblocks"
            || is_prefixed_digits(seg, 'b')
            || is_prefixed_digits(seg, 'g');
        if is_top {
            return Some((offset.checked_sub(1).map_or("", |end| &path[..end]), false));
        }
        offset += seg.len() + 1;
    }
    None
}

fn is_prefixed_digits(seg: &str, prefix: char) -> bool {
    seg.strip_prefix(prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Maps a Rune [`TextSelection`] inside rendered Markdown back to source UTF-8 byte segments in
/// `src` using [`Rendered::text_at`] and [`Rendered::source_ranges`].
///
/// Handles inline-code padding, BiDi isolate marks, tab expansion, chunked/windowed blocks,
/// diff lines, GitHub alerts, `<br>` breaks, and footnotes, and accurately disambiguates repeated
/// lines (e.g. selecting the 4th `"Add tests"`).
pub(crate) fn map_selection_to_anchor(src: &str, sel: &TextSelection) -> Option<CommentAnchor> {
    let display_quote = sel.text.trim().to_owned();
    if display_quote.is_empty() {
        return None;
    }
    let rendered = Rendered::new_with(src, crate::diagrams::markdown_dialect());
    let mut segments: Vec<SourceSegment> = Vec::new();
    let mut fallback_block_cursor = 0usize;
    let rendered_texts: Vec<&str> = rendered.texts().collect();

    for piece in &sel.texts {
        let q = piece.text.trim();
        if q.is_empty() {
            continue;
        }
        if let Some((root, explicit_root)) = markdown_root_for_path(piece.path()) {
            if let Some((bi, vis_range)) = rendered.text_at(root, piece) {
                fallback_block_cursor = fallback_block_cursor.max(bi);
                for r in rendered.source_ranges(src, bi, vis_range) {
                    if let Some(slice) = src.get(r.clone())
                        && !slice.is_empty()
                    {
                        segments.push(SourceSegment {
                            range: r,
                            text: slice.to_owned(),
                        });
                    }
                }
                continue;
            }
            if explicit_root {
                // Synthetic chrome inside the rendered Markdown (such as an alert's "Note" title
                // or a table truncation label) is intentionally unmapped and must not fall back
                // to matching unrelated prose elsewhere in the document.
                continue;
            }
        }

        // Fallback for synthetic paths without Markdown block keys.
        let block_idx = (fallback_block_cursor..rendered_texts.len())
            .find(|&bi| rendered_texts[bi].contains(q))
            .or_else(|| (0..rendered_texts.len()).find(|&bi| rendered_texts[bi].contains(q)));
        if let Some(bi) = block_idx {
            fallback_block_cursor = fallback_block_cursor.max(bi);
            let vis = rendered_texts[bi];
            let anchor = piece.range().start.min(vis.len());
            if let Some((pos, _)) = vis
                .match_indices(q)
                .min_by_key(|&(pos, _)| pos.abs_diff(anchor))
            {
                for r in rendered.source_ranges(src, bi, pos..(pos + q.len())) {
                    if let Some(slice) = src.get(r.clone())
                        && !slice.is_empty()
                    {
                        segments.push(SourceSegment {
                            range: r,
                            text: slice.to_owned(),
                        });
                    }
                }
                continue;
            }
        }

        // Last resort (e.g. unindexed custom block): search via the shared `Rendered` index.
        if let Some(ranges) = rendered.find(src, q, Case::Sensitive).into_iter().next() {
            for r in ranges {
                if let Some(slice) = src.get(r.clone())
                    && !slice.is_empty()
                {
                    segments.push(SourceSegment {
                        range: r,
                        text: slice.to_owned(),
                    });
                }
            }
        }
    }

    if segments.is_empty() {
        return None;
    }

    // Merge overlapping or immediately adjacent segments in source order.
    segments.sort_by_key(|s| s.range.start);
    let mut merged: Vec<SourceSegment> = Vec::with_capacity(segments.len());
    for seg in segments {
        if let Some(last) = merged.last_mut()
            && seg.range.start <= last.range.end
        {
            let new_end = last.range.end.max(seg.range.end);
            if let Some(slice) = src.get(last.range.start..new_end) {
                last.range.end = new_end;
                last.text = slice.to_owned();
            }
            continue;
        }
        merged.push(seg);
    }

    let first_start = merged.first()?.range.start;
    let last_end = merged.last()?.range.end;
    let source_prefix = suffix_chars(&src[..first_start], CONTEXT_CHARS);
    let source_suffix = prefix_chars(&src[last_end..], CONTEXT_CHARS);

    Some(CommentAnchor::Quote {
        display_quote,
        segments: merged,
        source_prefix,
        source_suffix,
        detached: false,
    })
}

fn prefix_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn suffix_chars(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(max_chars);
    chars[start..].iter().collect()
}

/// Key of a comment thread's highlight inside `Markdown::highlights`, for `scroll_into_view`
/// and `Markdown::on_highlight`.
pub(crate) fn highlight_key(comment_id: &str) -> String {
    format!("{HIGHLIGHT_KEY_PREFIX}{comment_id}")
}

/// Exact memo signature for the highlights drawn over the Markdown body: hashes open quoted
/// comment anchors and any draft quote anchor. Intentionally omits `active_comment` so clicking
/// a comment card highlights the card immediately without rebuilding a 500 KB document.
pub(crate) fn highlight_signature(
    comments: &[CommentThread],
    draft_anchor: Option<&CommentAnchor>,
) -> u64 {
    let mut h = DefaultHasher::new();
    for thread in comments {
        if thread.resolved {
            continue;
        }
        if let CommentAnchor::Quote {
            segments,
            detached: false,
            ..
        } = &thread.anchor
        {
            thread.id.hash(&mut h);
            for seg in segments {
                (seg.range.start, seg.range.end).hash(&mut h);
            }
        }
    }
    if let Some(CommentAnchor::Quote { segments, .. }) = draft_anchor {
        1u8.hash(&mut h);
        for seg in segments {
            (seg.range.start, seg.range.end).hash(&mut h);
        }
    }
    h.finish()
}

/// Builds `Markdown::highlights` entries for all open anchored comments (plus any in-progress
/// comment draft so the quoted text stays visually marked while typing).
pub(crate) fn highlights_for_comments(
    comments: &[CommentThread],
    draft_anchor: Option<&CommentAnchor>,
    k: &Kit,
) -> Vec<(Vec<Range<usize>>, Highlight)> {
    let accent = theme::accent(k);
    let passive_bg = accent.subtle;
    let draft_bg = accent.selection;
    let draft_ring = accent.border;

    let mut out = Vec::new();
    for thread in comments {
        if thread.resolved {
            continue;
        }
        if let CommentAnchor::Quote {
            segments,
            detached: false,
            ..
        } = &thread.anchor
        {
            let ranges: Vec<Range<usize>> = segments.iter().map(|s| s.range.clone()).collect();
            if ranges.is_empty() {
                continue;
            }
            let hl = Highlight::new()
                .bg(passive_bg)
                .radius(3.0)
                .key(highlight_key(&thread.id));
            out.push((ranges, hl));
        }
    }

    if let Some(CommentAnchor::Quote { segments, .. }) = draft_anchor {
        let ranges: Vec<Range<usize>> = segments.iter().map(|s| s.range.clone()).collect();
        if !ranges.is_empty() {
            let hl = Highlight::new()
                .bg(draft_bg)
                .ring(draft_ring, 1.0)
                .radius(3.0)
                .key("comment-draft-anchor");
            out.push((ranges, hl));
        }
    }

    out
}

/// Floating `Comment` pill rendered above the current text selection in an open artifact.
/// Reads `cx.selection_rects()` only when a settled selection snapshot exists (never during drags).
pub(crate) fn build_selection_pill(s: &AppState, cx: &Cx<AppState>, k: &Kit, layer: &mut Vec<El>) {
    let Some(OpenDoc::Artifact(doc)) = &s.open_doc else {
        return;
    };
    if doc.edit.is_some()
        || doc.composer.is_some()
        || doc.pending_selection.is_none()
    {
        return;
    }
    let Some(vp) = cx.layout(VIEWPORT_KEY) else {
        return;
    };
    let rects = cx.selection_rects();
    let Some(&[rx, ry, rw, rh]) = rects.first() else {
        return;
    };
    if ry + rh < vp[1] || ry > vp[1] + vp[3] {
        return;
    }
    let pill_w = 104.0;
    let pill_h = 30.0;
    let center_x = rx + rw * 0.5;
    let left = (center_x - pill_w * 0.5)
        .clamp(vp[0] + 8.0, (vp[0] + vp[2] - pill_w - 8.0).max(vp[0] + 8.0));
    let top = if ry - pill_h - 8.0 >= vp[1] + 4.0 {
        ry - pill_h - 8.0
    } else {
        (ry + rh + 6.0).min(vp[1] + vp[3] - pill_h - 4.0)
    };

    let c = &k.c;
    let pill = row()
        .key("artifact-selection-comment-pill")
        .pin(Some(left), Some(top), None, None)
        .h(pill_h)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(c.bg_base)
        .border(1.0, c.border_strong)
        .keeps_text_selection()
        .focusable(false)
        .on_press(|s: &mut AppState, tx: &mut Tx| s.begin_selection_comment(tx))
        .child(icon(glyph::PROMPT, 13.0).color(c.text_base).a11y_hidden())
        .child(
            text("Comment")
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .a11y_hidden(),
        )
        .child(
            text("⌘⇧M")
                .font(k.ty.text_xsmall)
                .color(c.text_faint)
                .a11y_hidden(),
        )
        .label("Comment on selection")
        .help("Comment on selection (⌘⇧M)");

    layer.push(k.interactive(pill));
}

/// Renders the Notion-style comments rail (`wide == true`) or compact bottom drawer (`wide == false`).
pub(crate) fn comments_panel(
    doc: &ArtifactDoc,
    snap: &ArtifactSnapshot,
    wide: bool,
    k: &Kit,
) -> El {
    let c = &k.c;
    let open_count = snap.comments.iter().filter(|c| !c.resolved).count();
    let resolved_count = snap.comments.len().saturating_sub(open_count);

    let mut list = col().w_full().gap(10.0);

    let new_composer = doc
        .composer
        .as_ref()
        .filter(|c| matches!(c.target, CommentTarget::New { .. }));
    if let Some(composer) = new_composer {
        list = list.child(new_comment_card(composer, k));
    }

    let visible: Vec<&CommentThread> = snap
        .comments
        .iter()
        .filter(|t| !t.resolved || doc.show_resolved)
        .collect();

    if visible.is_empty() && new_composer.is_none() {
        list = list.child(
            col()
                .w_full()
                .py(18.0)
                .px(12.0)
                .gap(4.0)
                .items_center()
                .child(
                    text("No open comments")
                        .font(k.ty.ui_medium)
                        .color(c.text_muted),
                )
                .child(
                    text("Select any text in the document to add an inline comment.")
                        .font(k.ty.small)
                        .color(c.text_faint)
                        .wrap(),
                ),
        );
    } else {
        for thread in visible {
            let active = doc.active_comment.as_deref() == Some(thread.id.as_str());
            let reply_composer = doc.composer.as_ref().filter(|c| {
                matches!(&c.target, CommentTarget::Reply { comment_id } if comment_id == &thread.id)
            });
            list = list.child(comment_thread_card(thread, active, reply_composer, k));
        }
    }

    let resolved_toggle = (resolved_count > 0).then(|| {
        Button::new(if doc.show_resolved {
            format!("Hide {resolved_count} resolved")
        } else {
            format!("Show {resolved_count} resolved")
        })
        .control_size(ControlSize::Small)
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut AppState| s.toggle_show_resolved_comments())
        .build(k)
        .key("artifact-comments-resolved-toggle")
    });

    let add_doc_comment = Button::new("New")
        .control_size(ControlSize::Small)
        .variant(ButtonVariant::Ghost)
        .help("Add a document-level comment")
        .on_press(|s: &mut AppState, tx: &mut Tx| s.begin_document_comment(tx))
        .build(k)
        .key("artifact-comments-new");

    let panel_header = row()
        .w_full()
        .h(34.0)
        .px(12.0)
        .gap(6.0)
        .center_y()
        .justify_between()
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(icon(glyph::PROMPT, 13.0).color(c.icon_muted).a11y_hidden())
                .child(
                    text(if open_count == 0 {
                        "Comments".to_owned()
                    } else {
                        format!("Comments ({open_count})")
                    })
                    .font(k.ty.ui_medium)
                    .color(c.text_base),
                ),
        )
        .child(
            row()
                .gap(4.0)
                .center_y()
                .children(resolved_toggle)
                .child(add_doc_comment)
                .children((!wide).then(|| {
                    IconButton::new(glyph::CLOSE)
                        .control_size(ControlSize::Small)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Hide comments")
                        .on_press(|s: &mut AppState| s.toggle_comments_drawer(true))
                        .build(k)
                        .key("artifact-comments-close")
                })),
        );

    let scroll_key = if wide {
        "artifact-comments-rail-scroll"
    } else {
        "artifact-comments-drawer-scroll"
    };
    let scroll_inner = col()
        .key(scroll_key)
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(12.0)
        .py(10.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(list);

    let scroll = rune_kit::scroll_bar(k, scroll_key, "artifact-comments-sb", scroll_inner)
        .w_full()
        .grow(1.0)
        .min_h(0.0);

    let panel = if wide {
        col()
            .key("artifact-comments-rail")
            .w(RAIL_WIDTH)
            .h_full()
            .min_h(0.0)
            .fill(c.bg_base)
            .child(panel_header)
            .child(el().w_full().h(1.0).fill(c.border_weak).a11y_hidden())
            .child(scroll)
    } else {
        col()
            .key("artifact-comments-drawer")
            .w_full()
            .h(260.0)
            .min_h(0.0)
            .fill(c.bg_base)
            .child(el().w_full().h(1.0).fill(c.border_weak).a11y_hidden())
            .child(panel_header)
            .child(el().w_full().h(1.0).fill(c.border_weak).a11y_hidden())
            .child(scroll)
    };
    panel.on_focus_within_change(|s: &mut AppState, within, _| {
        if within {
            s.mode = Mode::Insert;
            s.set_doc_focus(Some(DocFocus::Comment));
        } else {
            s.clear_doc_focus(DocFocus::Comment);
        }
    })
}

fn quote_snippet(anchor: &CommentAnchor, k: &Kit) -> Option<El> {
    let c = &k.c;
    match anchor {
        CommentAnchor::Document => None,
        CommentAnchor::Quote {
            display_quote,
            detached,
            ..
        } => {
            let trimmed: String = display_quote.trim().chars().take(90).collect();
            Some(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .child(
                        el().w(2.0)
                            .h(16.0)
                            .radius(1.0)
                            .fill(theme::accent(k).border)
                            .a11y_hidden(),
                    )
                    .child(
                        text(format!("\"{trimmed}\""))
                            .font(k.ty.text_xsmall)
                            .color(c.text_muted)
                            .truncate()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    )
                    .children(detached.then(|| {
                        Badge::new("Detached")
                            .variant(BadgeVariant::Warning)
                            .build(k)
                    })),
            )
        }
    }
}

/// Shared input + action row for both new comments and replies.
fn composer_body_and_actions(
    composer: &CommentComposer,
    placeholder: &str,
    batch_key: String,
    send_key: String,
    show_cancel: bool,
    k: &Kit,
) -> El {
    let empty = composer.body.text.trim().is_empty() || composer.sending;
    let input = TextArea::new(&composer.body)
        .label("Comment body")
        .placeholder(placeholder)
        .width(None)
        .auto_grow(2, 6)
        .return_inserts_newline(true)
        .on_edit(|s: &mut AppState| match &mut s.open_doc {
            Some(OpenDoc::Artifact(doc)) => match &mut doc.composer {
                Some(c) => &mut c.body,
                None => &mut s.draft,
            },
            _ => &mut s.draft,
        })
        .on_key_preview(|s: &mut AppState, ev: &KeyEvent, _| {
            if ev.key == Key::Escape {
                s.cancel_comment_composer();
                return true;
            }
            if ev.key == Key::Enter && (ev.mods.cmd || ev.mods.ctrl) {
                s.submit_comment_composer(ev.mods.shift);
                return true;
            }
            false
        })
        .build(k)
        .key(composer.focus_key())
        .w_full();

    col()
        .w_full()
        .gap(6.0)
        .child(input)
        .child(
            row()
                .w_full()
                .gap(6.0)
                .justify_end()
                .children(show_cancel.then(|| {
                    Button::new("Cancel")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Ghost)
                        .on_press(|s: &mut AppState| s.cancel_comment_composer())
                        .build(k)
                }))
                .child(
                    Button::new("Comment")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Neutral)
                        .disabled(empty)
                        .help("Save to review batch (⌘↵)")
                        .on_press(|s: &mut AppState| s.submit_comment_composer(false))
                        .build(k)
                        .key(batch_key),
                )
                .child(
                    Button::new("Send now")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Contrast)
                        .disabled(empty)
                        .help("Save and send to agent immediately (⇧⌘↵)")
                        .on_press(|s: &mut AppState| s.submit_comment_composer(true))
                        .build(k)
                        .key(send_key),
                ),
        )
}

fn new_comment_card(composer: &CommentComposer, k: &Kit) -> El {
    let c = &k.c;
    let anchor = composer.anchor().unwrap_or(&CommentAnchor::Document);
    let header_label = match anchor {
        CommentAnchor::Document => "Document comment",
        CommentAnchor::Quote { .. } => "New inline comment",
    };

    col()
        .key("artifact-new-comment-card")
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(c.layer_02)
        .border(1.0, theme::accent(k).border)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text(header_label)
                        .font(k.ty.text_xsmall)
                        .color(c.text_muted),
                )
                .child(
                    IconButton::new(glyph::CLOSE)
                        .control_size(ControlSize::Small)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Cancel comment")
                        .on_press(|s: &mut AppState| s.cancel_comment_composer())
                        .build(k),
                ),
        )
        .children(quote_snippet(anchor, k))
        .child(composer_body_and_actions(
            composer,
            "Write a comment…",
            "artifact-comment-batch".into(),
            "artifact-comment-send-now".into(),
            false,
            k,
        ))
}

fn comment_thread_card(
    thread: &CommentThread,
    active: bool,
    reply_composer: Option<&CommentComposer>,
    k: &Kit,
) -> El {
    let c = &k.c;
    let tid_select = thread.id.clone();
    let tid_resolve = thread.id.clone();
    let tid_reply = thread.id.clone();
    let resolved = thread.resolved;
    let has_anchor = matches!(
        &thread.anchor,
        CommentAnchor::Quote {
            detached: false,
            ..
        }
    );

    let mut messages_col = col().w_full().gap(8.0);
    for msg in &thread.messages {
        let who = match &msg.author {
            CommentAuthor::User => "You",
            CommentAuthor::Agent { .. } => "Agent",
        };
        let unsent = msg.is_unsent();
        messages_col = messages_col.child(
            col()
                .w_full()
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(text(who).font(k.ty.text_xsmall).color(c.text_muted))
                        .children(unsent.then(|| {
                            Badge::new("Unsent").variant(BadgeVariant::Accent).build(k)
                        })),
                )
                .child(
                    text(msg.body.clone())
                        .font(k.ty.small)
                        .color(if resolved { c.text_muted } else { c.text_base })
                        .wrap()
                        .w_full(),
                ),
        );
    }

    let reply_box = reply_composer.map(|composer| {
        col().w_full().pt(4.0).child(composer_body_and_actions(
            composer,
            "Write a reply…",
            format!("artifact-reply-batch-{}", thread.id),
            format!("artifact-reply-send-{}", thread.id),
            true,
            k,
        ))
    });

    let actions = reply_composer.is_none().then(|| {
        row()
            .w_full()
            .gap(4.0)
            .center_y()
            .child(
                Button::new("Reply")
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Ghost)
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        s.start_reply_comment(&tid_reply, tx);
                    })
                    .build(k)
                    .key(format!("artifact-comment-reply-{}", thread.id)),
            )
            .child(spacer())
            .child(
                IconButton::new(if resolved {
                    glyph::RESTORE
                } else {
                    glyph::CHECK
                })
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .label(if resolved {
                    "Reopen comment"
                } else {
                    "Resolve comment"
                })
                .help(if resolved {
                    "Reopen comment"
                } else {
                    "Resolve comment"
                })
                .on_press(move |s: &mut AppState| {
                    s.resolve_artifact_comment(&tid_resolve, !resolved);
                })
                .build(k)
                .key(format!("artifact-comment-resolve-{}", thread.id)),
            )
    });

    let border = if active {
        theme::accent(k).border
    } else {
        c.border_weak
    };
    let fill = if active { c.layer_03 } else { c.layer_02 };

    col()
        .key(format!("artifact-comment-card-{}", thread.id))
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(fill)
        .border(1.0, border)
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.select_artifact_comment(&tid_select);
            if has_anchor {
                tx.scroll_into_view(highlight_key(&tid_select));
            }
        })
        .children(quote_snippet(&thread.anchor, k))
        .child(messages_col)
        .children(actions)
        .children(reply_box)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::SelectedText;

    fn selection(parts: &[(&str, &str, Range<usize>)]) -> TextSelection {
        let texts = parts
            .iter()
            .map(|(path, s, range)| SelectedText {
                path: (*path).to_owned(),
                key: None,
                range: range.clone(),
                len: s.len(),
                whole: range.start == 0 && range.end == s.len(),
                text: s[range.clone()].to_owned(),
                content: (*s).to_owned(),
            })
            .collect();
        let text = parts
            .iter()
            .map(|(_, s, r)| &s[r.clone()])
            .collect::<Vec<_>>()
            .join("\n");
        TextSelection {
            texts,
            text,
            backward: false,
            truncated: false,
        }
    }

    #[test]
    fn maps_formatted_multiblock_and_repeated_block_selections_by_path() {
        let md = "\
# Plan

Rotate the **API tokens** daily.

- Add tests
- Add tests
- Add tests
- Add tests
";
        // Selection spanning inline bold formatting maps cleanly across `**` markers.
        let line = "Rotate the API tokens daily.";
        let sel = selection(&[("doc/b1", line, 7..27)]);
        let anchor = map_selection_to_anchor(md, &sel).expect("formatted anchor");
        let CommentAnchor::Quote {
            display_quote,
            segments,
            source_prefix,
            source_suffix,
            detached,
        } = anchor
        else {
            panic!("expected quote anchor");
        };
        assert_eq!(display_quote, "the API tokens daily");
        assert!(!detached);
        assert!(segments.len() >= 2, "should skip `**` markers: {segments:?}");
        let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "the API tokens daily");
        assert!(source_prefix.ends_with("Rotate "));
        assert!(source_suffix.starts_with('.'));

        // Selecting the 4th repeated "Add tests" (b2/i3/b0) anchors to the 4th, NOT the 1st!
        let fourth = selection(&[("doc/b2/i3/b0", "Add tests", 0..9)]);
        let anchor = map_selection_to_anchor(md, &fourth).expect("4th repeated item");
        let CommentAnchor::Quote { segments, .. } = anchor else {
            panic!("expected quote anchor");
        };
        assert_eq!(segments.len(), 1);
        let expected_fourth_pos = md.rfind("Add tests").unwrap();
        assert_eq!(segments[0].range, expected_fourth_pos..(expected_fourth_pos + 9));
    }

    #[test]
    fn maps_selections_around_inline_and_display_math() {
        let md = "\
# Identities

Euler wrote $e^{i\\pi} + 1 = 0$ cleanly.

$$
\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}
$$

Follow-up note after the integral.
";
        // Selection spanning inline math preserves exact Markdown source offsets.
        let para = "Euler wrote $e^{i\\pi} + 1 = 0$ cleanly.";
        let sel = selection(&[("doc/b1", para, 6..para.len() - 1)]);
        let anchor = map_selection_to_anchor(md, &sel).expect("inline math anchor");
        let CommentAnchor::Quote {
            display_quote,
            segments,
            detached,
            ..
        } = anchor
        else {
            panic!("expected quote anchor");
        };
        assert!(!detached);
        assert_eq!(display_quote, "wrote $e^{i\\pi} + 1 = 0$ cleanly");
        let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "wrote $e^{i\\pi} + 1 = 0$ cleanly");

        // Paragraph after a display math block (b3) still maps cleanly to its source range.
        let after = "Follow-up note after the integral.";
        let sel_after = selection(&[("doc/b3", after, 0..14)]);
        let anchor_after = map_selection_to_anchor(md, &sel_after).expect("post-math anchor");
        let CommentAnchor::Quote { segments, .. } = anchor_after else {
            panic!("expected quote anchor");
        };
        assert_eq!(segments.len(), 1);
        let expected = md.find("Follow-up note").unwrap();
        assert_eq!(segments[0].range, expected..(expected + 14));
    }

    #[test]
    fn maps_selections_inside_alerts_html_breaks_and_footnotes() {
        let md = "\
> [!NOTE]
> Keep **keys** rotated.<br>Audit weekly[^1].

[^1]: Rotation cadence is quarterly.
";
        let alert_body = "Keep keys rotated.\nAudit weekly¹.";
        let sel = selection(&[
            (
                "shell/doc-pane/doc-artifact-demo/b0/alert-title",
                "Note",
                0..4,
            ),
            (
                "shell/doc-pane/doc-artifact-demo/b0/#1/b0",
                alert_body,
                5..17,
            ),
        ]);
        let anchor = map_selection_to_anchor(md, &sel).expect("alert anchor");
        let CommentAnchor::Quote { segments, .. } = anchor else {
            panic!("expected quote anchor");
        };
        let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "keys rotated");
    }
}
