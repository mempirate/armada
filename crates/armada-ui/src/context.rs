//! The context inspector (`/context`): what fills the shown thread's context, and how much of
//! it the provider's cache served with each model call.

use armada_proto::{CallUse, ClientRequest, ContextKind, ContextPart, ContextReport, HarnessKind};
use rune::{Color, El, Tx, col, el, icon, row, spacer, text};
use rune_kit::{Dialog, Divider, Kit};

use crate::palette::ActiveOverlay;
use crate::{AppState, format_tokens};

/// How many calls the chart shows, a bar each.
const BARS: usize = 60;
const CHART_H: f32 = 88.0;
/// How many of a part's items show when it's opened.
const ITEMS_SHOWN: usize = 12;

/// What a call read from the cache, and what it didn't, as sRGB.
const FROM_CACHE: u32 = 0x8fb59a;
const SENT_NEW: u32 = 0xe59a55;

const fn label(kind: ContextKind) -> &'static str {
    match kind {
        ContextKind::System => "System prompt",
        ContextKind::Instructions => "AGENTS.md",
        ContextKind::Tools => "Tools",
        ContextKind::Mcp => "MCP tools",
        ContextKind::Summary => "Compaction summary",
        ContextKind::Prompts => "Your prompts",
        ContextKind::Replies => "Replies and thinking",
        ContextKind::ToolResults => "Tool results",
        ContextKind::Skills => "Skills read",
    }
}

fn color(kind: ContextKind) -> Color {
    Color::srgb(match kind {
        ContextKind::System => 0x8a8f98,
        ContextKind::Instructions => 0x4f8a63,
        ContextKind::Tools => 0x5b7fb5,
        ContextKind::Mcp => 0x8d6bb0,
        ContextKind::Summary => 0xb0708a,
        ContextKind::Prompts => 0xe59a55,
        ContextKind::Replies => 0xc15f3c,
        ContextKind::ToolResults => 0xd9b44a,
        ContextKind::Skills => 0x58a6a0,
    })
}

fn tokens(n: u64) -> String {
    format_tokens(usize::try_from(n).unwrap_or(usize::MAX))
}

/// `part` of `whole` in percent, but "<1%" rather than 0 for a little.
fn percent(part: u64, whole: u64) -> String {
    match (part as f64 / whole.max(1) as f64 * 100.0).round() as u64 {
        0 if part > 0 => "<1%".into(),
        n => format!("{n}%"),
    }
}

/// Why there's no split of the context.
const fn no_parts(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Claude => "What it's made of shows after the thread's next model call.",
        HarnessKind::Antigravity => {
            "Antigravity doesn't say what its context is made of, or what its cache served."
        }
        _ => "Armada can't tell yet what this agent's context is made of.",
    }
}

impl AppState {
    /// Opens the inspector for the shown thread and asks armadad for its report.
    pub(crate) fn open_context(&mut self, tx: &mut Tx) {
        let Some(thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            self.last_notice = Some("Start a thread first (⌘N), then inspect its context.".into());
            return self.close_overlay(tx);
        };
        self.send(ClientRequest::InspectContext {
            thread_id: thread_id.clone(),
        });
        self.overlay = ActiveOverlay::Context {
            thread_id,
            report: None,
            open: None,
        };
    }

    /// Asks again while the inspector shows thread `id`, whose context changed.
    pub(crate) fn refresh_context(&mut self, id: &str) {
        let ActiveOverlay::Context { thread_id, .. } = &self.overlay else {
            return;
        };
        if thread_id == id {
            let thread_id = thread_id.clone();
            self.send(ClientRequest::InspectContext { thread_id });
        }
    }

    /// armadad's answer; returns whether the inspector shows it.
    pub(crate) fn context_inspected(&mut self, id: &str, news: ContextReport) -> bool {
        match &mut self.overlay {
            ActiveOverlay::Context {
                thread_id, report, ..
            } if thread_id == id => {
                *report = Some(news);
                true
            }
            _ => false,
        }
    }

    fn toggle_context_part(&mut self, kind: ContextKind) {
        if let ActiveOverlay::Context { open, .. } = &mut self.overlay {
            *open = (*open != Some(kind)).then_some(kind);
        }
    }
}

pub(crate) fn build_inspector(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let ActiveOverlay::Context {
        thread_id,
        report,
        open,
    } = &s.overlay
    else {
        return;
    };
    let Some(thread) = s.threads.iter().find(|t| &t.id == thread_id) else {
        return;
    };
    let window = s
        .model_context_window(thread.harness, &thread.model)
        .map_or(0, |window| window as u64);
    let used = thread.context_tokens.unwrap_or(0);
    let parts = report.as_ref().map_or(&[][..], |r| &r.parts);

    let whole = match (used, window) {
        (0, _) => "Not known until the next model call".to_owned(),
        (used, 0) => format!("{} tokens", tokens(used)),
        (used, window) => format!(
            "{} of {} tokens · {}",
            tokens(used),
            tokens(window),
            percent(used, window)
        ),
    };
    let mut body = col()
        .key("context-inspector")
        .w_full()
        .px(16.0)
        .pt(4.0)
        .pb(20.0)
        .gap(14.0)
        .child(heading("In use", whole, k).key("context-in-use"))
        .child(window_bar(parts, used, window, k));
    body = match report {
        None => body.child(note("Asking armadad…", k).key("context-loading")),
        Some(report) if report.parts.is_empty() => {
            body.child(note(no_parts(thread.harness), k).key("context-empty"))
        }
        Some(report) => {
            let whole = report.parts.iter().map(|part| part.tokens).sum();
            let rows = report
                .parts
                .iter()
                .map(|part| part_row(part, whole, *open == Some(part.kind), k));
            body.child(col().key("context-parts").w_full().gap(2.0).children(rows))
        }
    };
    if let Some(report) = report.as_ref().filter(|r| r.total_calls > 0) {
        body = body
            .child(Divider::horizontal().build(k).key("context-cache-divider"))
            .children(cache_section(report, k));
    }
    if !parts.is_empty() {
        body = body.child(
            note(
                "Sizes marked ~ are estimates that add up to what the provider counted.",
                k,
            )
            .key("context-footnote"),
        );
    }
    Dialog::new("context-dialog", "Context")
        .description(thread.title.clone())
        .width(560.0)
        .fit()
        .body_scrollable(true)
        .click_outside(true)
        .open(true)
        .on_close_tx(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx))
        .child(body)
        .build(k, layer);
}

fn heading(title: &'static str, value: String, k: &Kit) -> El {
    row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
        .child(spacer())
        .child(text(value).font(k.ty.ui).color(k.c.text_muted))
}

fn note(said: &'static str, k: &Kit) -> El {
    text(said)
        .font(k.ty.small)
        .color(k.c.text_faint)
        .wrap()
        .w_full()
}

fn dot(color: Color) -> El {
    el().size(10.0, 10.0).radius(3.0).fill(color).a11y_hidden()
}

/// The whole window, filled by the parts, or by one bar of what's used.
fn window_bar(parts: &[ContextPart], used: u64, window: u64, k: &Kit) -> El {
    let whole = window.max(used).max(1) as f32;
    let piece = |tokens: u64, color| el().h_full().w_frac(tokens as f32 / whole).fill(color);
    let pieces: Vec<El> = if parts.is_empty() {
        vec![piece(used, k.c.icon_muted)]
    } else {
        parts
            .iter()
            .map(|part| piece(part.tokens, color(part.kind)))
            .collect()
    };
    row()
        .key("context-bar")
        .role("img")
        .label(format!("{} used", percent(used, window)))
        .w_full()
        .h(20.0)
        .fill(k.c.border_base)
        .clip_rounded(6.0)
        .children(pieces)
}

/// One part: its share, and opened, what it's made of.
fn part_row(part: &ContextPart, whole: u64, open: bool, k: &Kit) -> El {
    let c = &k.c;
    let kind = part.kind;
    // A single skill or server still has a name to tell.
    let named = matches!(kind, ContextKind::Skills | ContextKind::Mcp);
    let opens = part.items.len() > 1 || named;
    let figure = |label: String, width: f32, color| {
        row()
            .min_w(width)
            .justify_end()
            .child(text(label).font(k.ty.ui).color(color))
    };
    let chevron = opens.then(|| {
        icon(
            if open {
                k.glyph.chevron_down
            } else {
                k.glyph.caret_right
            },
            12.0,
        )
        .color(c.icon_faint)
        .a11y_hidden()
    });
    let mut line = row()
        .key("line")
        .w_full()
        .h(28.0)
        .px(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.sm)
        .child(dot(color(kind)))
        .child(text(label(kind)).font(k.ty.ui).color(c.text_base))
        .children(chevron)
        .child(spacer())
        .child(figure(
            format!("~{}", tokens(part.tokens)),
            56.0,
            c.text_base,
        ))
        .child(figure(percent(part.tokens, whole), 44.0, c.text_faint));
    if opens {
        line = k
            .interactive(line)
            .role("button")
            .label(label(kind))
            .expanded(open)
            .on_press(move |s: &mut AppState| s.toggle_context_part(kind));
    }
    let mut lines = col().key(format!("context-{kind:?}")).w_full().child(line);
    if open {
        let item = |name: String, size: u64| {
            row()
                .w_full()
                .h(24.0)
                .pl(24.0)
                .pr(6.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(name)
                        .font(k.ty.ui)
                        .color(c.text_muted)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .child(spacer())
                .child(figure(format!("~{}", tokens(size)), 56.0, c.text_muted))
                .child(figure(percent(size, whole), 44.0, c.text_faint))
        };
        let shown = part.items.iter().take(ITEMS_SHOWN);
        lines = lines.children(shown.map(|i| item(i.name.clone(), i.tokens)));
        if let Some(rest) = part.items.get(ITEMS_SHOWN..).filter(|r| !r.is_empty()) {
            let size = rest.iter().map(|i| i.tokens).sum();
            lines = lines.child(item(format!("{} more", rest.len()), size));
        }
    }
    lines
}

fn cache_section(report: &ContextReport, k: &Kit) -> [El; 4] {
    let CallUse {
        input,
        cached,
        written,
        output,
    } = report.total;
    let share = format!("{} of input read from it so far", percent(cached, input));
    let shown = &report.calls[report.calls.len().saturating_sub(BARS)..];
    let of = match report.total_calls {
        1 => "1 model call".to_owned(),
        all if all == shown.len() as u64 => format!("{all} model calls, oldest first"),
        all if shown.is_empty() => format!("{all} model calls"),
        all => format!("Latest {} of {all} model calls", shown.len()),
    };
    let key = |color, label: &'static str| {
        row()
            .gap(6.0)
            .center_y()
            .child(dot(Color::srgb(color)))
            .child(text(label).font(k.ty.small).color(k.c.text_muted))
    };
    let legend = row()
        .w_full()
        .gap(14.0)
        .center_y()
        .child(key(FROM_CACHE, "From cache"))
        .child(key(SENT_NEW, "Sent new"))
        .child(spacer())
        .child(text(of).font(k.ty.small).color(k.c.text_faint));
    let figures = [
        (cached, "from cache"),
        (written, "written to it"),
        (input.saturating_sub(cached + written), "not cached"),
        (output, "output"),
    ];
    let figures = figures.map(|(n, what)| {
        col()
            .grow(1.0)
            .gap(2.0)
            .child(text(tokens(n)).font(k.ty.ui_medium).color(k.c.text_base))
            .child(text(what).font(k.ty.small).color(k.c.text_faint))
    });
    [
        heading("Cache", share, k).key("context-cache-heading"),
        chart(shown, k),
        legend.key("context-cache-legend"),
        row()
            .key("context-cache-figures")
            .w_full()
            .gap(12.0)
            .children(figures),
    ]
}

/// A bar per call, as tall as its input: what came from the cache under what was new.
fn chart(calls: &[CallUse], k: &Kit) -> El {
    if calls.is_empty() {
        return note("The next model call starts the chart.", k).key("context-calls-empty");
    }
    let most = calls
        .iter()
        .map(|call| call.input)
        .max()
        .unwrap_or(0)
        .max(1) as f32;
    let bars = calls.iter().enumerate().map(|(n, call)| {
        let part = |tokens: u64, color| {
            el().w_full()
                .h(tokens as f32 / most * CHART_H)
                .fill(Color::srgb(color))
        };
        col()
            .key(format!("call-{n}"))
            .grow(1.0)
            .min_w(0.0)
            .max_w(18.0)
            .h_full()
            .justify_end()
            .help(format!(
                "{} of {} tokens from the cache ({})",
                tokens(call.cached),
                tokens(call.input),
                percent(call.cached, call.input)
            ))
            .child(part(call.input.saturating_sub(call.cached), SENT_NEW))
            .child(part(call.cached, FROM_CACHE))
    });
    row()
        .key("context-calls")
        .w_full()
        .h(CHART_H)
        .gap(2.0)
        .children(bars)
}
