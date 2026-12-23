//! References to threads in prompts: Markdown links like `[@Load Shedding](thread:0192…)`,
//! which clients show as `@Load Shedding`.

use std::borrow::Cow;
use std::ops::Range;

/// What a reference's link starts with, before the thread's id.
pub const THREAD_SCHEME: &str = "thread:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLink<'a> {
    pub at: Range<usize>,
    /// The title with its `@`.
    pub label: &'a str,
    pub id: &'a str,
}

/// The reference to thread `id`, called `title`.
pub fn thread_link(id: &str, title: &str) -> String {
    format!("[@{title}]({THREAD_SCHEME}{id})")
}

/// The references to threads in `text`, in order.
pub fn thread_links(text: &str) -> Vec<ThreadLink<'_>> {
    const MIDDLE: &str = "](thread:";
    let mut links = Vec::new();
    let mut from = 0;
    while let Some(middle) = text[from..].find(MIDDLE).map(|i| from + i) {
        let id_at = middle + MIDDLE.len();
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
            links.push(ThreadLink {
                at: start..end,
                label: &text[start + 1..middle],
                id,
            });
            from = end;
        }
    }
    links
}

/// `text` as clients show it: references to threads are only their titles.
pub fn plain_thread_links(text: &str) -> Cow<'_, str> {
    let links = thread_links(text);
    if links.is_empty() {
        return text.into();
    }
    let mut plain = String::with_capacity(text.len());
    let mut from = 0;
    for link in links {
        plain.push_str(&text[from..link.at.start]);
        plain.push_str(link.label);
        from = link.at.end;
    }
    plain.push_str(&text[from..]);
    plain.into()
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
}
