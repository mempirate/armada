//! Images sent with prompts (attachments) and the images replies show.
//!
//! Image bytes cross the wire base64-encoded ([`b64`]), never as paths: jarvisd may run on
//! another machine than the client.

use serde::{Deserialize, Serialize};

/// Most images one prompt carries (Claude's limit).
pub const MAX_IMAGES: usize = 20;
/// Most image bytes one prompt carries, all images together (Claude's limit).
pub const MAX_PROMPT_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Largest image jarvisd sends a client for a reply's `![…](path)`.
pub const MAX_SHOWN_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// An image sent with a prompt, as jarvisd keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    /// The file name it had (or `Pasted image.png`), for its label.
    pub name: String,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime: String,
}

/// An image a client sends with a prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NewAttachment {
    /// A new image: `data` is its bytes, base64. The client picks `id` (a UUIDv7), so it can
    /// show the image from its own copy at once.
    Upload {
        id: String,
        name: String,
        data: String,
    },
    /// An image jarvisd already keeps, from an earlier prompt (an edited or recalled one).
    Keep { attachment: Attachment },
}

/// An image a client asks jarvisd for ([`crate::ClientRequest::FetchImage`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageSource {
    /// An image sent with a prompt.
    Attachment { id: String },
    /// An image a reply shows (`![…](path)`): a path as the reply wrote it, absolute or
    /// relative to the thread's workspace, maybe `file://`.
    File { path: String },
}

/// The image type `bytes` hold, by their first bytes: one the models all take, or `None`.
pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// The file extension for an [`image_mime`] type.
pub fn image_extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// Standard base64 (with padding), for image bytes on the wire.
pub mod b64 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// The bytes `text` encodes, or `None` when it isn't base64.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let text = text.trim_end_matches('=').as_bytes();
        if text.len() % 4 == 1 {
            return None;
        }
        let mut out = Vec::with_capacity(text.len() * 3 / 4);
        for chunk in text.chunks(4) {
            let mut n = 0u32;
            for (i, &c) in chunk.iter().enumerate() {
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                };
                n |= u32::from(v) << (18 - 6 * i);
            }
            for i in 0..chunk.len() - 1 {
                out.push((n >> (16 - 8 * i)) as u8);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_every_length() {
        assert_eq!(b64::encode(b"Man"), "TWFu");
        assert_eq!(b64::encode(b"Ma"), "TWE=");
        assert_eq!(b64::encode(b"M"), "TQ==");
        let bytes: Vec<u8> = (0..=255).collect();
        for len in 0..bytes.len() {
            let text = b64::encode(&bytes[..len]);
            assert_eq!(b64::decode(&text).as_deref(), Some(&bytes[..len]), "{len}");
        }
        assert_eq!(b64::decode("not base64!"), None);
        assert_eq!(b64::decode("TWFuT"), None);
    }

    #[test]
    fn image_types_are_known_by_their_bytes() {
        assert_eq!(image_mime(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(image_mime(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(image_mime(b"GIF89a.."), Some("image/gif"));
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_mime(b"%PDF-1.7"), None);
        assert_eq!(image_extension("image/jpeg"), "jpg");
    }

    #[test]
    fn attachments_round_trip_as_json() {
        let sent = NewAttachment::Upload {
            id: crate::new_id(),
            name: "shot.png".into(),
            data: b64::encode(b"\x89PNG\r\n\x1a\n"),
        };
        let json = serde_json::to_string(&sent).unwrap();
        assert!(json.contains(r#""kind":"upload""#), "{json}");
        assert_eq!(serde_json::from_str::<NewAttachment>(&json).unwrap(), sent);
        let source = ImageSource::File {
            path: "docs/diagram.png".into(),
        };
        let json = serde_json::to_string(&source).unwrap();
        assert_eq!(serde_json::from_str::<ImageSource>(&json).unwrap(), source);
    }
}
