//! Images: those sent with prompts (attachments) and those replies show (`![…](path)`).
//! armadad has their bytes; the UI asks for each once and keeps it decoded in [`Pictures`].

use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use armada_proto::{Attachment, ImageSource, MAX_PROMPT_IMAGE_BYTES, image_mime};
use rune::{Cx, El, Image, ImageCache, Transition, Tx, col, el, row, text};
use rune_kit::{Kit, Preview, PreviewFrame, Spinner};

use crate::AppState;
use crate::palette::ActiveOverlay;

/// What a picture is found by: the thread a reply image's path is relative to ("" for an
/// attachment, which is the same in every thread), and its source.
pub(crate) type PictureKey = (String, ImageSource);

/// The key of `source` as thread `thread_id` shows it.
pub(crate) fn picture_key(thread_id: &str, source: &ImageSource) -> PictureKey {
    match source {
        ImageSource::Attachment { .. } => (String::new(), source.clone()),
        ImageSource::File { .. } => (thread_id.to_owned(), source.clone()),
    }
}

/// The key of an image sent with a prompt.
pub(crate) fn attachment_key(id: &str) -> PictureKey {
    (String::new(), ImageSource::Attachment { id: id.to_owned() })
}

pub(crate) enum Picture {
    /// Asked armadad for it.
    Fetching,
    Loaded {
        image: Image,
    },
    Failed(String),
}

/// The images the UI has, decoded or decoding, by [`PictureKey`].
#[derive(Default)]
pub(crate) struct Pictures {
    cache: Option<ImageCache>,
    map: HashMap<PictureKey, Picture>,
    /// How many loaded pictures had finished decoding at the last [`Pictures::settle`].
    decoded: usize,
    /// Changes whenever a picture does: views that show pictures rebuild on it.
    pub(crate) rev: u64,
}

impl Pictures {
    /// Decodes on `cache`, whose waker tells the app a picture finished.
    pub(crate) fn set_cache(&mut self, cache: ImageCache) {
        self.cache = Some(cache);
    }

    pub(crate) fn get(&self, key: &PictureKey) -> Option<&Picture> {
        self.map.get(key)
    }

    pub(crate) fn contains(&self, key: &PictureKey) -> bool {
        self.map.contains_key(key)
    }

    pub(crate) fn fetching(&mut self, key: PictureKey) {
        self.map.insert(key, Picture::Fetching);
        self.rev += 1;
    }

    /// Starts decoding `bytes` as the picture for `key`.
    pub(crate) fn load(&mut self, key: PictureKey, bytes: Arc<[u8]>, _mime: String) {
        let cache = self
            .cache
            .get_or_insert_with(|| ImageCache::new(Arc::new(|| {})));
        let image = cache.load(bytes);
        self.map.insert(key, Picture::Loaded { image });
        self.rev += 1;
    }

    pub(crate) fn fail(&mut self, key: PictureKey, why: String) {
        self.map.insert(key, Picture::Failed(why));
        self.rev += 1;
    }

    /// Waits for every loaded picture to decode, for scenes and tests.
    pub(crate) fn wait_all(&mut self) {
        for picture in self.map.values() {
            if let Picture::Loaded { image, .. } = picture {
                let _ = image.wait();
            }
        }
        self.settle();
    }

    /// Notes pictures that finished decoding since the last call; returns whether any did,
    /// so views that check readiness rebuild.
    pub(crate) fn settle(&mut self) -> bool {
        let decoded = self
            .map
            .values()
            .filter(|p| matches!(p, Picture::Loaded { image, .. } if image.is_ready()))
            .count();
        let changed = decoded != self.decoded;
        self.decoded = decoded;
        if changed {
            self.rev += 1;
        }
        changed
    }

    /// The pictures thread `thread_id`'s replies show, by their source as written.
    pub(crate) fn shown_in(&self, thread_id: &str) -> ReplyImages {
        let shown = self.map.iter().filter_map(|((thread, source), picture)| {
            let ImageSource::File { path } = source else {
                return None;
            };
            let Picture::Loaded { image, .. } = picture else {
                return None;
            };
            (thread == thread_id).then(|| (path.clone(), image.clone()))
        });
        Rc::new(shown.collect())
    }
}

/// The in-window image viewer, when open: fits the picture inside the window over a scrim with
/// drag-to-pan, pinch/⌘-scroll/buttons to zoom, double-click or `0` to fit, and Esc or clicking
/// outside to close.
pub(crate) fn build_viewer(s: &AppState, cx: &Cx<AppState>, k: &Kit, layer: &mut Vec<El>) {
    let ActiveOverlay::Image { key, title } = &s.overlay else {
        return;
    };
    let reduced = cx.is_reduced_motion();
    let scrim = el()
        .key("image-preview-scrim")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rune::Color::BLACK.alpha(if k.dark { 0.72 } else { 0.56 }))
        .a11y_hidden();
    let scrim = if reduced {
        scrim.transition(Transition::none())
    } else {
        scrim
            .transition(Transition::opacity())
            .token_motion(k.motion.overlay)
    };
    layer.push(scrim);

    let title_pill = (!title.is_empty()).then(|| {
        let pill = row()
            .key("image-preview-title")
            .h(k.text_size(28.0))
            .px(12.0)
            .max_w(320.0)
            .center_y()
            .radius(k.radius.lg)
            .fill(k.c.layer_01)
            .child(
                text(title.clone())
                    .font(k.ty.ui)
                    .color(k.c.text_base)
                    .truncate(),
            );
        k.elevate(pill, &k.elevation.floating)
    });

    let label = if title.is_empty() {
        "Image".to_owned()
    } else {
        title.clone()
    };

    match s.pictures.get(key) {
        Some(Picture::Loaded { image })
            if image.error().is_none()
                && image
                    .intrinsic_size()
                    .is_some_and(|[w, h]| w > 0.0 && h > 0.0) =>
        {
            let natural = image.intrinsic_size().expect("checked positive size");
            let picture = k.elevate(
                el()
                    .key("image-preview-picture")
                    .pixels(image.pixels())
                    .border(1.0, k.c.border_weak),
                &k.elevation.overlay,
            );
            let (ww, wh) = cx.window_size();
            let mut preview = Preview::new(
                |s: &mut AppState| &mut s.image_zoom,
                natural,
                picture,
            )
            .label(label)
            .on_close(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx));
            if let Some(pill) = title_pill {
                preview = preview.leading(pill);
            }
            layer.push(preview.build(&s.image_zoom, k, [ww, wh], reduced));
        }
        Some(Picture::Loaded { image }) if image.error().is_some() => {
            let card = viewer_status_card("This image can't be shown.", None, k);
            let mut frame = PreviewFrame::new(card)
                .label(label)
                .on_close(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx));
            if let Some(pill) = title_pill {
                frame = frame.leading(pill);
            }
            layer.push(frame.build(k));
        }
        Some(Picture::Failed(why)) => {
            let card = viewer_status_card("This image can't be shown.", Some(why.as_str()), k);
            let mut frame = PreviewFrame::new(card)
                .label(label)
                .on_close(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx));
            if let Some(pill) = title_pill {
                frame = frame.leading(pill);
            }
            layer.push(frame.build(k));
        }
        None | Some(Picture::Fetching) | Some(Picture::Loaded { .. }) => {
            let card = k.elevate(
                row()
                    .key("image-preview-loading")
                    .gap(8.0)
                    .px(16.0)
                    .py(12.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(Spinner::new().size(14.0).build(k))
                    .child(text("Loading image…").font(k.ty.ui).color(k.c.text_muted)),
                &k.elevation.overlay,
            );
            let mut frame = PreviewFrame::new(card)
                .label(label)
                .on_close(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx));
            if let Some(pill) = title_pill {
                frame = frame.leading(pill);
            }
            layer.push(frame.build(k));
        }
    }
}

fn viewer_status_card(heading: &str, detail: Option<&str>, k: &Kit) -> El {
    let card = col()
        .key("image-preview-error")
        .gap(4.0)
        .px(18.0)
        .py(14.0)
        .max_w(360.0)
        .center()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(text(heading.to_owned()).font(k.ty.ui_medium).color(k.c.text_base))
        .children(detail.map(|d| {
            text(d.to_owned())
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
        }));
    k.elevate(card, &k.elevation.overlay)
}

/// The pictures a thread's replies show, by source as written, for [`rune_kit::Markdown::images`].
pub(crate) type ReplyImages = Rc<HashMap<String, Image>>;

/// An image in the composer, waiting to be sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DraftImage {
    pub(crate) attachment: Attachment,
    /// The bytes of a new image; `None` for one armadad already keeps (from an edited or
    /// recalled prompt).
    pub(crate) upload: Option<Arc<[u8]>>,
}

impl DraftImage {
    /// An image armadad keeps, sent again.
    pub(crate) fn kept(attachment: Attachment) -> Self {
        Self {
            attachment,
            upload: None,
        }
    }
}

/// A file's bytes when it holds an image the models take, else `None` (so its path goes
/// in the text instead).
pub(crate) fn read_image_file(path: &Path) -> Option<Result<Vec<u8>, String>> {
    let name = path.display();
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut head = [0u8; 12];
    let n = std::io::Read::read(&mut std::fs::File::open(path).ok()?, &mut head).ok()?;
    image_mime(&head[..n])?;
    if meta.len() > MAX_PROMPT_IMAGE_BYTES as u64 {
        let mib = MAX_PROMPT_IMAGE_BYTES / (1024 * 1024);
        return Some(Err(format!("{name} is over {mib} MiB")));
    }
    Some(std::fs::read(path).map_err(|err| format!("{name}: {err}")))
}

/// The sources of the images Markdown `text` shows (`![alt](src)`), as written, without
/// web images: armadad doesn't fetch those.
pub(crate) fn markdown_images(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("![") {
        rest = &rest[at + 2..];
        let Some(close) = rest.find("](") else {
            break;
        };
        // The alt text stays on one line, without brackets.
        if rest[..close].contains(['\n', ']']) {
            continue;
        }
        let after = &rest[close + 2..];
        // Only a finished link: mid-stream, `![x](/tmp/pl` isn't a path yet.
        let src = match after.strip_prefix('<') {
            Some(angled) => angled.find('>').map(|end| &angled[..end]),
            None => after.find([')', ' ', '\n']).map(|end| &after[..end]),
        };
        if let Some(src) = src.filter(|s| !s.is_empty()) {
            let web = ["http://", "https://", "data:"]
                .iter()
                .any(|scheme| src.to_ascii_lowercase().starts_with(scheme));
            if !web && !found.iter().any(|f| f == src) {
                found.push(src.to_owned());
            }
        }
        rest = after;
    }
    found
}

/// How a [`thumbnail`] fits its picture.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fit {
    /// A square, the picture cropped to fill it.
    Square,
    /// At the picture's own aspect ratio, up to three times as wide as tall.
    Natural,
}

/// A picture `height` tall, or a placeholder while it loads (or saying why it can't).
pub(crate) fn thumbnail(
    picture: Option<&Picture>,
    name: &str,
    height: f32,
    fit: Fit,
    k: &Kit,
) -> El {
    let c = &k.c;
    let frame = |e: El| {
        e.h(height)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md)
            .border(1.0, c.border_weak)
    };
    match picture {
        Some(Picture::Loaded { image, .. }) if image.error().is_none() => {
            let shown = match fit {
                Fit::Square => el()
                    .w(height)
                    .pixels_fit(image.pixels(), rune::SurfaceFit::Fill),
                Fit::Natural => el().pixels(image.pixels()).max_w(height * 3.0),
            };
            frame(shown).role("image").label(name.to_owned())
        }
        Some(Picture::Loaded { .. } | Picture::Failed(_)) => {
            let why = match picture {
                Some(Picture::Failed(why)) => why.clone(),
                _ => "it couldn't be decoded".into(),
            };
            frame(el().w(height).fill(c.layer_01).center())
                .role("image")
                .label(format!("{name} (unavailable)"))
                .help(format!("{name}: {why}"))
                .child(
                    rune::text("?")
                        .font(k.ty.ui)
                        .color(c.text_faint)
                        .a11y_hidden(),
                )
        }
        None | Some(Picture::Fetching) => frame(el().w(height).fill(c.layer_01))
            .role("image")
            .label(format!("{name} (loading)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_name_their_images_but_web_ones_are_left_alone() {
        let text = "See ![plot](out/plot.png) and ![a](<dir with space/b.jpg>).\n\
                    ![web](https://example.com/x.png) ![t](c.png \"title\") ![plot](out/plot.png)\n\
                    `not ![x]` and [link](y.png)";
        assert_eq!(
            markdown_images(text),
            ["out/plot.png", "dir with space/b.jpg", "c.png"]
        );
        assert!(
            markdown_images("Here: ![plot](/tmp/pl").is_empty(),
            "still streaming"
        );
        assert_eq!(markdown_images("![plot](/tmp/plot.png)"), ["/tmp/plot.png"]);
    }
}
