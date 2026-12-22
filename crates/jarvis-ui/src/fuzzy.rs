#![forbid(unsafe_code)]

use rune::{El, Span, text};
use rune_kit::Kit;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i32,
    /// Byte indices of matched characters in the original haystack.
    pub byte_positions: Vec<usize>,
}

/// Lowercases a query once per filter pass, for [`fuzzy_match`] and [`fuzzy_scan`].
pub fn query_chars(query: &str) -> Vec<char> {
    query.trim().chars().flat_map(char::to_lowercase).collect()
}

/// Greedily matches as much of the lowercased `query` as `haystack` allows, in order.
/// Returns how many query chars matched, their score, and their byte positions.
pub fn fuzzy_scan(haystack: &str, query: &[char]) -> (usize, i32, Vec<usize>) {
    let mut positions = Vec::with_capacity(query.len());
    let mut score: i32 = 0;
    let mut prev_orig: Option<char> = None;
    let mut prev_match_char_idx: Option<usize> = None;

    for (char_idx, (byte_idx, orig)) in haystack.char_indices().enumerate() {
        let Some(&want) = query.get(positions.len()) else {
            break;
        };
        let lower = orig.to_lowercase().next().unwrap_or(orig);
        if lower == want {
            positions.push(byte_idx);
            score += 10;

            match prev_orig {
                None => score += 16,
                Some(prev) => {
                    let is_boundary = matches!(prev, ' ' | '-' | '_' | '/' | '.' | ':' | '&')
                        || (orig.is_uppercase() && prev.is_lowercase());
                    if is_boundary {
                        score += 12;
                    }
                }
            }

            if let Some(prev) = prev_match_char_idx {
                if char_idx == prev + 1 {
                    score += 14;
                } else {
                    score -= (char_idx - prev - 1).min(8) as i32;
                }
            } else {
                // Mild penalty for starting late in the string.
                score -= (char_idx.min(12)) as i32;
            }

            prev_match_char_idx = Some(char_idx);
        }
        prev_orig = Some(orig);
    }

    (positions.len(), score, positions)
}

/// Subsequence fuzzy matcher with bonuses for prefix, word-boundary, and consecutive hits.
/// `query` comes from [`query_chars`]; an empty query matches with score 0 and no highlights.
pub fn fuzzy_match(haystack: &str, query: &[char]) -> Option<FuzzyMatch> {
    if query.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            byte_positions: Vec::new(),
        });
    }
    let (matched, score, byte_positions) = fuzzy_scan(haystack, query);
    // Prefer shorter titles when match quality ties.
    (matched == query.len()).then(|| FuzzyMatch {
        score: score - (haystack.chars().take(64).count() / 4) as i32,
        byte_positions,
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn fm(haystack: &str, query: &str) -> Option<FuzzyMatch> {
        fuzzy_match(haystack, &query_chars(query))
    }

    #[test]
    fn subsequence_fuzzy_matches_and_ranks_word_boundaries() {
        let m = fm("Canvas & ACP Architecture", "cnv").expect("should match");
        assert_eq!(m.byte_positions, vec![0, 2, 3]);

        let exact = fm("JARVIS Prototype", "jarvis").unwrap();
        let scattered = fm("Just Another Random Very Interesting Session", "jarvis").unwrap();
        assert!(exact.score > scattered.score);

        assert!(fm("JARVIS Prototype", "xyz").is_none());
    }
}
