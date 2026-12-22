#![forbid(unsafe_code)]

pub use jarvis_proto::fuzzy::{fuzzy_match, fuzzy_scan, match_path, query_chars};
use rune::{El, Span, text};
use rune_kit::Kit;

/// Renders `label` as one text element with matched characters highlighted in the theme accent.
pub fn highlighted_label(label: &str, byte_positions: &[usize], k: &Kit) -> El {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &start in byte_positions {
        let end = start + label[start..].chars().next().map_or(1, char::len_utf8);
        match ranges.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => ranges.push((start, end)),
        }
    }
    let spans: Vec<Span> = ranges
        .into_iter()
        .map(|(start, end)| {
            Span::new(start, end)
                .weight(k.ty.ui_medium.weight)
                .color(k.c.text_accent)
        })
        .collect();
    text(label)
        .font(k.ty.ui_compact)
        .color(k.c.text_base)
        .spans(spans)
        .truncate()
}
