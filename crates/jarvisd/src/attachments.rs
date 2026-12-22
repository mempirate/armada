//! The images sent with prompts: kept as files under `$JARVIS_HOME/attachments`, named by
//! id, so threads show them after a restart. Nanocode keeps its own copy of what a prompt
//! sent, so a file is only needed again to show it (or to resend it with an edited prompt).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jarvis_proto::{
    Attachment, HarnessKind, MAX_IMAGES, MAX_PROMPT_IMAGE_BYTES, NewAttachment, b64,
    image_extension, image_mime, is_id,
};
use nanocode::backend::Prompt;
use nanocode::codex::UserInput;

/// What an attachment's name is cut to, in chars.
const NAME_LIMIT: usize = 120;
const EXTENSIONS: [&str; 4] = ["png", "jpg", "gif", "webp"];

#[derive(Clone, Debug)]
pub(crate) struct AttachmentStore {
    dir: PathBuf,
}

impl AttachmentStore {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The file attachment `id` is kept in, if there is one.
    fn find(&self, id: &str) -> Option<(PathBuf, &'static str)> {
        if !is_id(id) {
            return None;
        }
        EXTENSIONS.iter().find_map(|ext| {
            let path = self.dir.join(format!("{id}.{ext}"));
            path.is_file().then_some((path, *ext))
        })
    }

    /// Where `attachment` is kept.
    pub(crate) fn path(&self, attachment: &Attachment) -> PathBuf {
        self.dir.join(format!(
            "{}.{}",
            attachment.id,
            image_extension(&attachment.mime)
        ))
    }

    /// Checks and keeps the images a prompt sends, within what the models take.
    pub(crate) fn accept(&self, sent: Vec<NewAttachment>) -> Result<Vec<Attachment>, String> {
        if sent.len() > MAX_IMAGES {
            return Err(format!("A prompt can carry at most {MAX_IMAGES} images"));
        }
        let mut total = 0;
        let mut uploads = Vec::new();
        let mut kept = Vec::new();
        for (at, new) in sent.into_iter().enumerate() {
            match new {
                NewAttachment::Upload { id, name, data } => {
                    let name = clean_name(&name);
                    if !is_id(&id) {
                        return Err(format!("{name}: an image needs a UUIDv7 id"));
                    }
                    let bytes = b64::decode(&data)
                        .ok_or_else(|| format!("{name}: the image data isn't base64"))?;
                    let mime = image_mime(&bytes).ok_or_else(|| {
                        format!("{name}: only PNG, JPEG, GIF and WebP images can be sent")
                    })?;
                    total += bytes.len();
                    let attachment = Attachment {
                        id,
                        name,
                        mime: mime.to_owned(),
                    };
                    uploads.push((at, attachment, bytes));
                }
                NewAttachment::Keep { attachment } => {
                    let (path, _) = self.find(&attachment.id).ok_or_else(|| {
                        format!("{}: that image is no longer kept", attachment.name)
                    })?;
                    total += std::fs::metadata(&path).map_or(0, |m| m.len() as usize);
                    kept.push((at, attachment));
                }
            }
        }
        if total > MAX_PROMPT_IMAGE_BYTES {
            let mib = MAX_PROMPT_IMAGE_BYTES / (1024 * 1024);
            return Err(format!(
                "A prompt's images can be at most {mib} MiB together"
            ));
        }
        std::fs::create_dir_all(&self.dir)
            .map_err(|err| format!("Could not keep the images: {err}"))?;
        let mut all = kept;
        for (at, attachment, bytes) in uploads {
            let path = self.path(&attachment);
            // An id names one image: a client resending it can't swap the picture.
            if !path.exists() {
                let partial = path.with_extension("partial");
                std::fs::write(&partial, &bytes)
                    .and_then(|()| std::fs::rename(&partial, &path))
                    .map_err(|err| format!("Could not keep {}: {err}", attachment.name))?;
            }
            all.push((at, attachment));
        }
        all.sort_by_key(|(at, _)| *at);
        Ok(all.into_iter().map(|(_, a)| a).collect())
    }

    /// Attachment `id`'s type and bytes.
    pub(crate) fn read(&self, id: &str) -> Result<(&'static str, Vec<u8>), String> {
        let (path, ext) = self.find(id).ok_or("That image is no longer kept")?;
        let bytes = std::fs::read(&path).map_err(|err| format!("Reading the image: {err}"))?;
        let mime = image_mime(&bytes).unwrap_or(match ext {
            "jpg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "image/png",
        });
        Ok((mime, bytes))
    }

    /// Deletes the files of `gone` that no thread still shows (`used`).
    pub(crate) fn remove_unused<'a>(
        &self,
        gone: impl IntoIterator<Item = &'a str>,
        used: &HashSet<&str>,
    ) {
        for id in gone {
            if !used.contains(id)
                && let Some((path, _)) = self.find(id)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// The prompt Nanocode runs for `text` and its images. Pi takes images only inline (a
    /// `data:` URL); the others get the file, which also tells the agent where it is.
    pub(crate) fn prompt(&self, text: &str, images: &[Attachment], harness: HarnessKind) -> Prompt {
        if images.is_empty() {
            return Prompt::new(text);
        }
        let mut items = Vec::new();
        if !text.is_empty() {
            items.push(UserInput::Text {
                text: text.to_owned(),
            });
        }
        for image in images {
            let path = self.path(image);
            let item = if harness == HarnessKind::Pi {
                match std::fs::read(&path) {
                    Ok(bytes) => UserInput::Image {
                        image_url: format!("data:{};base64,{}", image.mime, b64::encode(&bytes)),
                        detail: None,
                    },
                    Err(err) => UserInput::Text {
                        text: format!("[the image {} could not be read: {err}]", image.name),
                    },
                }
            } else {
                UserInput::LocalImage { path, detail: None }
            };
            items.push(item);
        }
        Prompt::content(items)
    }
}

/// An image's file name as a label: no directories, control characters or length.
fn clean_name(name: &str) -> String {
    let name = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(NAME_LIMIT)
        .collect();
    if name.trim().is_empty() {
        "Pasted image".into()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_proto::new_id;

    pub(crate) const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn store() -> AttachmentStore {
        AttachmentStore::new(std::env::temp_dir().join(format!("jarvis-att-{}", new_id())))
    }

    fn upload(name: &str, bytes: &[u8]) -> NewAttachment {
        NewAttachment::Upload {
            id: new_id(),
            name: name.into(),
            data: b64::encode(bytes),
        }
    }

    #[test]
    fn images_are_checked_kept_and_read_back() {
        let store = store();
        let kept = store.accept(vec![upload("../../shot.png", PNG)]).unwrap();
        assert_eq!(kept[0].name, "shot.png", "a name is only a label");
        assert_eq!(kept[0].mime, "image/png");
        assert_eq!(
            store.read(&kept[0].id).unwrap(),
            ("image/png", PNG.to_vec())
        );

        // An earlier image comes along by reference, in the order sent.
        let again = store
            .accept(vec![
                upload("b.png", PNG),
                NewAttachment::Keep {
                    attachment: kept[0].clone(),
                },
            ])
            .unwrap();
        assert_eq!(again[1], kept[0]);

        let err = store
            .accept(vec![upload("doc.pdf", b"%PDF-1.7")])
            .unwrap_err();
        assert!(err.contains("only PNG"), "{err}");
        let many = (0..=MAX_IMAGES).map(|_| upload("x.png", PNG)).collect();
        assert!(store.accept(many).is_err());
        let bad_id = NewAttachment::Upload {
            id: "../escape".into(),
            name: "x.png".into(),
            data: b64::encode(PNG),
        };
        assert!(store.accept(vec![bad_id]).is_err());
        assert!(store.read("../threads").is_err());

        store.remove_unused([kept[0].id.as_str()], &HashSet::new());
        assert!(store.read(&kept[0].id).is_err());
        std::fs::remove_dir_all(&store.dir).unwrap();
    }

    #[test]
    fn pi_gets_images_inline_and_the_others_get_the_file() {
        let store = store();
        let kept = store.accept(vec![upload("a.png", PNG)]).unwrap();
        let items = |prompt: Prompt| match prompt.instruction {
            nanocode::backend::PromptInput::Content(items) => items,
            other => panic!("{other:?}"),
        };
        let claude = items(store.prompt("look", &kept, HarnessKind::Claude));
        assert!(matches!(&claude[0], UserInput::Text { text } if text == "look"));
        assert!(
            matches!(&claude[1], UserInput::LocalImage { path, .. } if *path == store.path(&kept[0]))
        );
        let pi = items(store.prompt("", &kept, HarnessKind::Pi));
        assert_eq!(pi.len(), 1, "no empty text");
        assert!(
            matches!(&pi[0], UserInput::Image { image_url, .. } if image_url.starts_with("data:image/png;base64,"))
        );
        std::fs::remove_dir_all(&store.dir).unwrap();
    }
}
