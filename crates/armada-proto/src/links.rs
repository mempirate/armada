//! References to threads and artifacts in prompts: Markdown links like
//! `[@Load Shedding](thread:0192…)` and `[@Auth Plan](artifact:0192…)`, which clients show
//! as `@Load Shedding` and `@Auth Plan`.

use std::borrow::Cow;
use std::ops::Range;

/// What a thread reference's link starts with, before the thread's id.
pub const THREAD_SCHEME: &str = "thread:";
/// What an artifact reference's link starts with, before the artifact's id.
pub const ARTIFACT_SCHEME: &str = "artifact:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLink<'a> {
    pub at: Range<usize>,
    /// The title with its `@`.
    pub label: &'a str,
    pub id: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactLink<'a> {
    pub at: Range<usize>,
    /// The title with its `@`.
    pub label: &'a str,
    pub id: &'a str,
}

/// The reference to thread `id`, called `title`.
pub fn thread_link(id: &str, title: &str) -> String {
    format!("[@{title}]({THREAD_SCHEME}{id})")
}

/// The reference to artifact `id`, called `title`.
pub fn artifact_link(id: &str, title: &str) -> String {
    format!("[@{title}]({ARTIFACT_SCHEME}{id})")
}

/// Finds all `[@label](<scheme><id>)` links in `text`, in order.
fn scheme_links<'a>(text: &'a str, scheme: &str) -> Vec<(Range<usize>, &'a str, &'a str)> {
    let middle_pat = format!("]({scheme}");
    let mut links = Vec::new();
    let mut from = 0;
    while let Some(middle) = text[from..].find(&middle_pat).map(|i| from + i) {
        let id_at = middle + middle_pat.len();
        let id = text[id_at..].split(')').next().unwrap_or_default();
        let closed = text[id_at + id.len()..].starts_with(')');
        let start = text[from..middle].rfind("[@").map(|i| from + i);
        from = id_at;
        if let Some(start) = start
            && closed
            && !id.is_empty()
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !text[start..middle].contains('\n')
        {
            let end = id_at + id.len() + 1;
            links.push((start..end, &text[start + 1..middle], id));
            from = end;
        }
    }
    links
}

/// The references to threads in `text`, in order.
pub fn thread_links(text: &str) -> Vec<ThreadLink<'_>> {
    scheme_links(text, THREAD_SCHEME)
        .into_iter()
        .map(|(at, label, id)| ThreadLink { at, label, id })
        .collect()
}

/// The references to artifacts in `text`, in order.
pub fn artifact_links(text: &str) -> Vec<ArtifactLink<'_>> {
    scheme_links(text, ARTIFACT_SCHEME)
        .into_iter()
        .map(|(at, label, id)| ArtifactLink { at, label, id })
        .collect()
}

/// `text` as clients show it: references to threads and artifacts are only their `@Title`.
pub fn plain_thread_links(text: &str) -> Cow<'_, str> {
    let mut spans: Vec<(Range<usize>, &str)> = scheme_links(text, THREAD_SCHEME)
        .into_iter()
        .chain(scheme_links(text, ARTIFACT_SCHEME))
        .map(|(at, label, _)| (at, label))
        .collect();
    if spans.is_empty() {
        return text.into();
    }
    spans.sort_by_key(|(at, _)| at.start);
    let mut plain = String::with_capacity(text.len());
    let mut from = 0;
    for (at, label) in spans {
        if at.start < from {
            continue;
        }
        plain.push_str(&text[from..at.start]);
        plain.push_str(label);
        from = at.end;
    }
    plain.push_str(&text[from..]);
    plain.into()
}

/// A local file link normalized from Markdown (`file://`, `#fragment`, `?query`, `%20`,
/// trailing `:line` / `:line:col`).
///
/// Returns `None` for empty strings, `thread:`/`artifact:` references, or web/data URLs.
/// Otherwise yields up to 3 candidate path strings from most-literal to `:line[:col]` stripped.
pub fn local_link_candidates(link: &str) -> Option<Vec<String>> {
    let raw = link.trim();
    if raw.is_empty() || raw.starts_with(THREAD_SCHEME) || raw.starts_with(ARTIFACT_SCHEME) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if ["http://", "https://", "mailto:", "www.", "data:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return None;
    }
    let trimmed = raw.strip_prefix("file://").unwrap_or(raw);
    if trimmed.contains("://") {
        return None;
    }
    let clean = trimmed.split(['#', '?']).next()?.replace("%20", " ");
    if clean.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(3);
    let mut candidate = clean.as_str();
    for _ in 0..3 {
        out.push(candidate.to_owned());
        let Some((head, tail)) = candidate.rsplit_once(':') else {
            break;
        };
        if head.is_empty() || tail.is_empty() || !tail.chars().all(|c| c.is_ascii_digit()) {
            break;
        }
        candidate = head;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_links_are_found_and_shown_as_titles() {
        let link = thread_link("0192-ab", "Fix [ui] bugs");
        let text = format!("Ask {link}, not [@me](https://x.y) or [@a](thread:) or {link}");
        let found = thread_links(&text);
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].label, found[0].id), ("@Fix [ui] bugs", "0192-ab"));
        assert_eq!(&text[found[0].at.clone()], link);
        assert_eq!(
            plain_thread_links(&text),
            "Ask @Fix [ui] bugs, not [@me](https://x.y) or [@a](thread:) or @Fix [ui] bugs"
        );
    }

    #[test]
    fn artifact_links_are_found_and_shown_as_titles() {
        let a = artifact_link("0192-cd", "Auth Plan");
        let t = thread_link("0192-ab", "Backend");
        let text = format!("Review {a} with {t} (ignore [@x](artifact:))");
        let found = artifact_links(&text);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].label, found[0].id), ("@Auth Plan", "0192-cd"));
        assert_eq!(
            plain_thread_links(&text),
            "Review @Auth Plan with @Backend (ignore [@x](artifact:))"
        );
    }

    #[test]
    fn local_link_candidates_strip_scheme_fragments_and_line_numbers() {
        assert_eq!(
            local_link_candidates("file:///tmp/my%20doc.md:12:4#top"),
            Some(vec![
                "/tmp/my doc.md:12:4".into(),
                "/tmp/my doc.md:12".into(),
                "/tmp/my doc.md".into(),
            ])
        );
        assert_eq!(local_link_candidates("https://example.com/a.md"), None);
        assert_eq!(local_link_candidates("thread:0192-ab"), None);
        assert_eq!(local_link_candidates("artifact:0192-cd"), None);
    }
}
