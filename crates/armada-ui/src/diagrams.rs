//! Mermaid diagrams in replies. Markdown's own card draws them; Armada lays them out as wide as
//! the transcript pane (past the reading column), shrinks a wide one to fit instead of cropping
//! its middle, and opens one in a zoomable, pannable viewer from the button on its card (or `d`
//! on a message in navigation mode).

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use rune::{Cx, El, Tx, col, text};
use rune_kit::{
    Canvas, ControlSize, CopyButton, DiagramFrame, Dialog, IconButton, IconButtonVariant, Kit,
    Markdown, MarkdownStyle, ZoomPan,
};

use crate::AppState;
use crate::glyph;
use crate::palette::ActiveOverlay;

/// The reading column's widest, as the transcript lays it out.
pub(crate) const COLUMN_MAX_W: f32 = 780.0;
/// What a diagram card adds around its drawing: padding on both sides and a hairline border
/// (rune-mermaid's `CARD_PAD` and border).
const CARD_CHROME: f32 = 2.0 * 16.0 + 2.0;
/// The widths diagrams take step by this much, so resizing the window rebuilds them less often.
const WIDTH_STEP: f32 = 16.0;
/// The key of the viewer's pane, whose size the canvas fits the diagram to.
const VIEWER_PANE: &str = "diagram-viewer-pane";
/// The key of the viewer's canvas, focused so `+`, `-` and `0` zoom.
pub(crate) const VIEWER_CANVAS: &str = "diagram-viewer-canvas";
/// Space around the viewer, from the window's edges.
const VIEWER_MARGIN: f32 = 28.0;
/// Height of the viewer's header row.
const VIEWER_HEADER_H: f32 = 52.0;
/// How much each zoom button steps (as `+` and `-` on the canvas do).
const ZOOM_STEP: f32 = std::f32::consts::SQRT_2;
/// How many laid-out drawings (for card widths and the viewer) the cache keeps before it starts
/// over.
const CACHE_CAP: usize = 48;

/// How wide the transcript lets a reply's text and its diagrams be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DiagramRoom {
    /// The width of a reply's text in the reading column.
    pub(crate) column: f32,
    /// The pane's width inside its padding: what a diagram may take.
    pub(crate) wide: f32,
}

impl Hash for DiagramRoom {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.column.to_bits().hash(state);
        self.wide.to_bits().hash(state);
    }
}

impl DiagramRoom {
    /// The room in a transcript whose content (inside its padding) is `content` points wide, as
    /// last laid out (before the first layout, the reading column alone), for replies set in
    /// `inset` points on each side of the column.
    pub(crate) fn new(content: Option<f32>, inset: f32) -> Self {
        let content = content
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(COLUMN_MAX_W);
        let column = (content.min(COLUMN_MAX_W) - 2.0 * inset).max(1.0);
        let wide = ((content / WIDTH_STEP).floor() * WIDTH_STEP).max(column);
        Self { column, wide }
    }
}

/// Parse-time Markdown dialect shared by transcripts, document previews, and artifact selection
/// mapping so GitHub callout alerts, `<br>` line breaks, and footnotes render and anchor
/// identically everywhere.
pub(crate) fn markdown_dialect() -> rune_kit::markdown::Dialect {
    rune_kit::markdown::Dialect::new()
        .alerts(true)
        .html_breaks(true)
        .footnotes(true)
}

/// `k`'s Markdown style with Armada's link styling and diagrams laid out for `room`'s full width,
/// shrunk as far as it takes to fit, never cropped.
pub(crate) fn markdown_style(k: &Kit, room: DiagramRoom) -> MarkdownStyle {
    let accent = crate::theme::accent(k);
    MarkdownStyle::from_kit(k)
        .link(k.c.text_base)
        .link_underline(accent.underline)
        .linked_code_chip(accent.subtle, 1.0, 4.0)
        .diagram_max_width(room.wide)
        .diagram_min_scale(0.0)
}

/// `md` with its diagrams framed for `room`: each card as wide as its drawing wants (from the
/// reading column up to the pane), centred on the column, with a button that opens the viewer.
pub(crate) fn framed(md: Markdown, room: DiagramRoom, style: &MarkdownStyle, k: &Kit) -> Markdown {
    let key = (room, k.dark, crate::theme::accent(k).color);
    let (style, k) = (style.clone(), k.clone());
    md.diagram_frame(move |card, d| frame(card, d, room, &style, &k))
        .diagram_frame_key(key)
}

fn frame(card: El, d: &DiagramFrame<'_>, room: DiagramRoom, style: &MarkdownStyle, k: &Kit) -> El {
    // While a fence streams in, its card takes the whole room rather than laying the diagram
    // out a second time per line to measure it; it settles to its own width once it closes.
    let natural = (!d.open)
        .then(|| natural_width(d.source, style, room.wide, k.dark))
        .flatten();
    let width = natural.map_or(room.wide, |w| {
        (w + CARD_CHROME).clamp(room.column, room.wide)
    });
    let shift = ((width - room.column) / 2.0).max(0.0);
    let mut holder = col()
        .key(format!("diagram-{}", d.index))
        .w(width)
        .ml(-shift)
        .child(card);
    if !d.open {
        let source = d.source.to_owned();
        let open = IconButton::new(glyph::EXPAND)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label("Open diagram")
            .on_press(move |s: &mut AppState, tx: &mut Tx| s.open_diagram(source.clone(), tx))
            .build(k)
            .key("open-diagram")
            .pin(None, Some(6.0), Some(6.0), None);
        holder = holder.child(open);
    }
    holder
}

/// A laid-out drawing, as the cache keeps it.
#[derive(Clone)]
struct Laid {
    el: El,
    size: [f32; 2],
    surface: rune::Color,
}

thread_local! {
    static DRAWINGS: RefCell<HashMap<u64, Option<Laid>>> = RefCell::new(HashMap::new());
}

/// `src` laid out for a card `width` points wide at its own size (never shrunk), from the
/// cache when it was before; `None` when it doesn't draw.
fn laid_out(src: &str, style: &MarkdownStyle, width: f32, dark: bool) -> Option<Laid> {
    let mut h = DefaultHasher::new();
    (src, width.to_bits(), dark).hash(&mut h);
    let key = h.finish();
    if let Some(hit) = DRAWINGS.with_borrow(|cache| cache.get(&key).cloned()) {
        return hit;
    }
    let natural = style.clone().diagram_min_scale(1.0);
    let laid = rune_kit::mermaid::drawing(src, &natural, width).map(|d| Laid {
        el: d.el,
        size: d.size,
        surface: d.surface,
    });
    DRAWINGS.with_borrow_mut(|cache| {
        if cache.len() >= CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, laid.clone());
    });
    laid
}

/// How wide `src` draws at its own size when laid out for `width` points.
fn natural_width(src: &str, style: &MarkdownStyle, width: f32, dark: bool) -> Option<f32> {
    laid_out(src, style, width, dark).map(|l| l.size[0])
}

/// The Mermaid diagrams in Markdown `src`, in order: each ```` ```mermaid ```` fence's lines.
pub(crate) fn sources(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut open: Option<(String, Vec<&str>)> = None;
    for line in src.lines() {
        let trimmed = line.trim_start();
        match &mut open {
            None => {
                let fence: String = trimmed
                    .chars()
                    .take_while(|c| *c == '`' || *c == '~')
                    .collect();
                let lang = trimmed[fence.len()..].split_whitespace().next();
                if fence.len() >= 3 && lang == Some("mermaid") {
                    open = Some((fence, Vec::new()));
                }
            }
            Some((fence, lines)) => {
                let closes = trimmed.starts_with(fence.as_str())
                    && trimmed
                        .trim_end()
                        .chars()
                        .all(|c| c == fence.chars().next().unwrap_or('`'));
                if closes {
                    out.push(lines.join("\n"));
                    open = None;
                } else {
                    lines.push(line);
                }
            }
        }
    }
    out
}

impl AppState {
    /// Opens the first diagram in message `id` of the shown thread (`d` in navigation mode);
    /// `false` when it has none.
    pub(crate) fn open_message_diagram(&mut self, id: &str, tx: &mut Tx) -> bool {
        let Some(msg) = self
            .current_thread()
            .and_then(|t| t.messages.iter().find(|m| m.id == id))
        else {
            return false;
        };
        let Some(source) = crate::transcript::answer_texts(msg)
            .flat_map(sources)
            .next()
        else {
            return false;
        };
        self.open_diagram(source, tx);
        true
    }

    /// Opens Mermaid `source` in the diagram viewer, fitted to it.
    pub(crate) fn open_diagram(&mut self, source: String, tx: &mut Tx) {
        self.overlay = ActiveOverlay::Diagram { source };
        self.diagram_zoom = ZoomPan::new();
        tx.focus(VIEWER_CANVAS, false);
    }
}

/// The diagram viewer, when it's open: the diagram laid out as it reads best for the window
/// (not turned to fit the column), fitted to the pane, with drag to pan, ⌘-scroll or pinch to
/// zoom, double-click or `0` to fit, and `+`/`-` to step.
pub(crate) fn build_viewer(s: &AppState, cx: &Cx<AppState>, k: &Kit, layer: &mut Vec<El>) {
    let ActiveOverlay::Diagram { source } = &s.overlay else {
        return;
    };
    let (ww, wh) = cx.window_size();
    let width = (ww - 2.0 * VIEWER_MARGIN).max(320.0);
    let height = (wh - 2.0 * VIEWER_MARGIN).max(240.0);
    let pane = cx
        .layout_size(VIEWER_PANE)
        .unwrap_or([width, height - VIEWER_HEADER_H]);
    // Laid out for the pane's width in steps, so a resize doesn't lay it out again each frame.
    let layout_w = ((pane[0] / 64.0).floor() * 64.0).max(COLUMN_MAX_W);
    let style = MarkdownStyle::from_kit(k);
    let laid = laid_out(source, &style, layout_w, k.dark);

    let zoom_button = |glyph, label: &'static str, f: fn(&mut ZoomPan, &mut Tx)| {
        IconButton::new(glyph)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label(label)
            .on_press(move |s: &mut AppState, tx: &mut Tx| f(&mut s.diagram_zoom, tx))
            .build(k)
    };
    let actions = vec![
        zoom_button(glyph::ZOOM_OUT, "Zoom out", |z, tx| {
            z.zoom_by(1.0 / ZOOM_STEP, tx)
        })
        .key("zoom-out"),
        zoom_button(glyph::ZOOM_IN, "Zoom in", |z, tx| z.zoom_by(ZOOM_STEP, tx)).key("zoom-in"),
        zoom_button(glyph::FIT, "Fit to window", |z, tx| z.fit(tx)).key("zoom-fit"),
        CopyButton::new(source.clone())
            .control_size(ControlSize::Small)
            .help("Copy Mermaid source")
            .build(k)
            .key("copy-source"),
    ];

    let body = match laid {
        Some(laid) => {
            let canvas = Canvas::new(|s: &mut AppState| &mut s.diagram_zoom, laid.size, laid.el)
                .key(VIEWER_CANVAS)
                .label("Diagram")
                .padding(24.0)
                .min_scale(0.05)
                .max_scale(4.0)
                .build(&s.diagram_zoom, pane);
            col()
                .key(VIEWER_PANE)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .fill(laid.surface)
                .child(canvas)
        }
        None => col()
            .key(VIEWER_PANE)
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .child(
                text("This diagram can't be drawn.")
                    .font(k.ty.ui)
                    .color(k.c.text_muted),
            ),
    };
    Dialog::new("diagram-viewer", "Diagram")
        .description("Drag to pan · ⌘-scroll or pinch to zoom · double-click or 0 to fit")
        .width(width)
        .height(height)
        .layer_margin(VIEWER_MARGIN)
        .header_actions(actions)
        .click_outside(true)
        .open(true)
        .on_close_tx(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx))
        .child(body)
        .build(k, layer);
}
