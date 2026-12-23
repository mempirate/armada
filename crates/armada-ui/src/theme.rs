//! Armada's look on top of the opencode kit: its warm palette and butter-yellow accent, harness marks in muted brand hues, and the icons it uses.

use std::sync::{LazyLock, OnceLock};

use armada_proto::HarnessKind;
use rune::{Color, El, Icon, icon, row, text};
use rune_kit::{DialogMetrics, Kit, PopupRowMetrics};
use rune_theme_opencode::icons;

/// OpenCode's icons, by what Armada uses them for.
pub mod glyph {
    use super::{Icon, icons};

    pub static SEND: &Icon = &icons::ARROW_UP;
    pub static NEW_THREAD: &Icon = &icons::NEW_SESSION;
    pub static ADD: &Icon = &icons::PLUS_SMALL;
    pub static RENAME: &Icon = &icons::PENCIL_LINE;
    pub static FORK: &Icon = &icons::FORK;
    pub static BRANCH: &Icon = &icons::BRANCH;
    pub static COMPACT: &Icon = &icons::COLLAPSE;
    pub static CONNECTED: &Icon = &CONNECTED_ICON;
    pub static DISCONNECTED: &Icon = &DISCONNECTED_ICON;
    pub static FOLDER: &Icon = &icons::FOLDER;
    pub static FILE: &Icon = &icons::FILE_DOCUMENT;
    pub static REMOVE: &Icon = &icons::CLOSE_SMALL;
    pub static MODEL: &Icon = &icons::MODELS;
    pub static PROMPT: &Icon = &icons::PROMPT;
    pub static THOUGHT: &Icon = &icons::BRAIN;
    pub static DISCLOSE: &Icon = &icons::CHEVRON_RIGHT;
    pub static CURRENT: &Icon = &icons::CHECK_SMALL;
    pub static INSPECTOR: &Icon = &icons::LAYOUT_RIGHT;
    pub static ARCHIVE: &Icon = &icons::ARCHIVE;
    pub static RESTORE: &Icon = &icons::OUTLINE_UNDO;
    pub static DELETE: &Icon = &icons::OUTLINE_TRASH;
    pub static INBOX: &Icon = &icons::BUBBLE_5;
    pub static EXPAND: &Icon = &icons::OUTLINE_MAXIMIZE;
    pub static ZOOM_IN: &Icon = &icons::OUTLINE_MAGNIFIER_PLUS;
    pub static ZOOM_OUT: &Icon = &icons::OUTLINE_MAGNIFIER_MINUS;
    pub static FIT: &Icon = &icons::OUTLINE_EXPAND;

    static CONNECTED_ICON: Icon = Icon {
        name: "armada-connected",
        view: 24.0,
        body: r#"<path d="M16.3 7.7L22 2M2 22L7.7 16.3M9.3 17.3a2.4 2.4 0 0 0 3.4 0L15 15l-6-6-2.3 2.3a2.4 2.4 0 0 0 0 3.4ZM9 9l6 6 2.3-2.3a2.4 2.4 0 0 0 0-3.4l-2.6-2.6a2.4 2.4 0 0 0-3.4 0Z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    static DISCONNECTED_ICON: Icon = Icon {
        name: "armada-disconnected",
        view: 24.0,
        body: r#"<path d="M19 5L22 2M2 22L5 19M6.3 20.3a2.4 2.4 0 0 0 3.4 0L12 18l-6-6-2.3 2.3a2.4 2.4 0 0 0 0 3.4ZM7.5 13.5L10 11M10.5 16.5L13 14M12 6l6 6 2.3-2.3a2.4 2.4 0 0 0 0-3.4l-2.6-2.6a2.4 2.4 0 0 0-3.4 0Z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };
}

/// The light palette, sampled from the reference screenshot (`image_1.png`): yellow-tinted warm
/// surfaces and cool near-black ink. The butter-yellow accent for what the user did is our own.
mod light {
    /// The window around the panel, and the sidebar.
    pub const SHELL: u32 = 0xf7f7f2;
    /// The main panel, the composer and dialogs.
    pub const PANEL: u32 = 0xfcfbf6;
    /// Code blocks and filled fields.
    pub const RAISED: u32 = 0xf0efeb;
    /// Chips and the strongest fill.
    pub const RAISED_2: u32 = 0xe8e7e3;
    /// Hairlines: the panel seam, code-block edges.
    pub const BORDER_WEAK: u32 = 0xe1e1dc;
    /// The composer's border.
    pub const BORDER: u32 = 0xdeded9;
    pub const TEXT: u32 = 0x0a0d12;
    pub const TEXT_MUTED: u32 = 0x4f5057;
    pub const TEXT_FAINT: u32 = 0x838386;
    /// The selected sidebar row.
    pub const SELECTION: u32 = 0xf7edbf;
    /// The user's bubble: fill, edge and text.
    pub const ACCENT: u32 = 0xfbeeb2;
    pub const ACCENT_BORDER: u32 = 0xe4cf84;
    pub const ACCENT_INK: u32 = 0x232c20;
    /// The send button with a draft: the bubble's ink, with a butter arrow.
    pub const ACCENT_SOLID_HOVER: u32 = 0x3a4634;
    /// Link underlines: the warm yellow accent, deepened enough to read cleanly on `PANEL`.
    pub const ACCENT_UNDERLINE: u32 = 0xd4b122;
    pub const ACCENT_UNDERLINE_HOVER: u32 = 0xb08e00;
    /// Harness marks: each brand's hue, muted to sit in the palette (clay, sage, slate, ochre).
    pub const MARK_CLAUDE: u32 = 0xc15f3c;
    pub const MARK_CODEX: u32 = 0x4f7d5a;
    pub const MARK_ANTIGRAVITY: u32 = 0x4f6a96;
    pub const MARK_PI: u32 = 0xa07a2c;
}

/// The same palette for dark mode (no reference; the light one's hues at dark lightnesses).
mod dark {
    pub const SHELL: u32 = 0x11110f;
    pub const PANEL: u32 = 0x191916;
    pub const RAISED: u32 = 0x24241f;
    pub const RAISED_2: u32 = 0x2d2d28;
    pub const BORDER_WEAK: u32 = 0x2a2a25;
    pub const BORDER: u32 = 0x36362f;
    pub const TEXT: u32 = 0xf3f2ec;
    pub const TEXT_MUTED: u32 = 0xaaa9a2;
    pub const TEXT_FAINT: u32 = 0x7f7f79;
    pub const SELECTION: u32 = 0x332e19;
    pub const ACCENT: u32 = 0x3e3718;
    pub const ACCENT_BORDER: u32 = 0x635826;
    pub const ACCENT_INK: u32 = 0xf3e9b9;
    pub const ACCENT_SOLID_HOVER: u32 = 0xfbf3cc;
    pub const ACCENT_UNDERLINE: u32 = 0xd8bd51;
    pub const ACCENT_UNDERLINE_HOVER: u32 = 0xecd469;
    pub const MARK_CLAUDE: u32 = 0xe08a68;
    pub const MARK_CODEX: u32 = 0x86b08c;
    pub const MARK_ANTIGRAVITY: u32 = 0x8aa3cc;
    pub const MARK_PI: u32 = 0xd1ac5e;
}

/// The opencode kit in Armada's colours, with OpenCode's 36 point search-list rows and its
/// 12 point dialog corners.
pub fn kit(dark: bool) -> &'static Kit {
    fn build(dark: bool) -> Kit {
        let mut k = rune_theme_opencode::kit(dark).clone();
        let hex = Color::srgb;
        let c = &mut k.c;
        macro_rules! paint {
            ($p:ident) => {{
                c.page = hex($p::SHELL);
                c.bg_deep = hex($p::SHELL);
                c.surface_base = hex($p::SHELL);
                c.bg_base = hex($p::PANEL);
                c.layer_01 = hex($p::PANEL);
                c.layer_02 = hex($p::RAISED);
                c.layer_03 = hex($p::RAISED_2);
                c.border_weak = hex($p::BORDER_WEAK);
                c.border_muted = hex($p::BORDER_WEAK);
                c.border_base = hex($p::BORDER);
                c.text_base = hex($p::TEXT);
                c.text_strong = hex($p::TEXT);
                c.text_muted = hex($p::TEXT_MUTED);
                c.text_weak = hex($p::TEXT_FAINT);
                c.text_faint = hex($p::TEXT_FAINT);
                c.icon_base = hex($p::TEXT_MUTED);
                c.icon_muted = hex($p::TEXT_FAINT);
                // The sidebar paints its selected row in `pressed`.
                c.pressed = hex($p::SELECTION);
            }};
        }
        if dark {
            paint!(dark);
        } else {
            paint!(light);
        }
        k.roles.link = Some(k.c.text_base);
        k.metrics.dialog = Some(DialogMetrics {
            radius: 12.0,
            ..DialogMetrics::kit(&k)
        });
        k.metrics.popup_row = Some(PopupRowMetrics {
            height: 36.0,
            radius: k.radius.md,
            ..PopupRowMetrics::kit(&k)
        });
        k
    }
    static LIGHT: LazyLock<Kit> = LazyLock::new(|| build(false));
    static DARK: LazyLock<Kit> = LazyLock::new(|| build(true));
    if dark { &DARK } else { &LIGHT }
}

/// The secondary accent: marks what the user did (their messages, the send button), apart
/// from the kit's cobalt `text_accent`, which marks interaction (matches, focus, progress).
#[derive(Clone, Copy, Debug)]
pub struct Accent {
    /// A tinted surface, e.g. the user's message bubble.
    pub subtle: Color,
    /// The border around `subtle`.
    pub border: Color,
    /// Text on `subtle`.
    pub ink: Color,
    /// A solid fill, e.g. the send button: the ink, so it pairs with the bubble.
    pub solid: Color,
    /// `solid` under the pointer.
    pub solid_hover: Color,
    /// Text or an icon on `solid`: the bubble's fill.
    pub on_solid: Color,
    /// Link underline in the warm yellow accent.
    pub underline: Color,
    /// Link underline under the pointer.
    pub underline_hover: Color,
}

/// The secondary accent for one appearance.
pub fn accent(dark: bool) -> &'static Accent {
    fn build(dark: bool) -> Accent {
        let hex = Color::srgb;
        macro_rules! accent {
            ($p:ident) => {
                Accent {
                    subtle: hex($p::ACCENT),
                    border: hex($p::ACCENT_BORDER),
                    ink: hex($p::ACCENT_INK),
                    solid: hex($p::ACCENT_INK),
                    solid_hover: hex($p::ACCENT_SOLID_HOVER),
                    on_solid: hex($p::ACCENT),
                    underline: hex($p::ACCENT_UNDERLINE),
                    underline_hover: hex($p::ACCENT_UNDERLINE_HOVER),
                }
            };
        }
        if dark { accent!(dark) } else { accent!(light) }
    }
    static ACCENTS: [OnceLock<Accent>; 2] = [OnceLock::new(), OnceLock::new()];
    ACCENTS[dark as usize].get_or_init(|| build(dark))
}

/// The colour of a harness's mark: its brand's hue, muted to sit in Armada's palette.
fn harness_ink(harness: HarnessKind, dark: bool) -> Color {
    macro_rules! ink {
        ($p:ident) => {
            match harness {
                HarnessKind::Claude => $p::MARK_CLAUDE,
                HarnessKind::Codex => $p::MARK_CODEX,
                HarnessKind::Antigravity => $p::MARK_ANTIGRAVITY,
                HarnessKind::Pi => $p::MARK_PI,
                HarnessKind::LocalEcho => $p::TEXT_FAINT,
            }
        };
    }
    Color::srgb(if dark { ink!(dark) } else { ink!(light) })
}

/// The provider mark of a harness, when OpenCode has one.
pub fn provider_icon(harness: HarnessKind) -> Option<&'static Icon> {
    let name = match harness {
        HarnessKind::Claude => "anthropic",
        HarnessKind::Codex => "openai",
        HarnessKind::Antigravity => "google",
        HarnessKind::Pi | HarnessKind::LocalEcho => return None,
    };
    rune_theme_opencode::provider_icons::named(name)
}

/// A harness's avatar, `size` points square: its provider mark (or initial) alone, in the
/// harness's ink, with no tile behind it.
pub fn harness_avatar(harness: HarnessKind, size: f32, k: &Kit) -> El {
    let ink = harness_ink(harness, k.dark);
    let glyph = match provider_icon(harness) {
        Some(mark) => icon(mark, (size * 0.86).round()).color(ink),
        None => {
            let initial = harness.label().chars().next().unwrap_or('J').to_string();
            text(initial).font(k.ty.small_medium).color(ink)
        }
    };
    row().size(size, size).center().a11y_hidden().child(glyph)
}

#[cfg(test)]
mod tests {
    use super::{accent, kit};

    #[test]
    fn both_appearances_resolve_with_legible_solid() {
        for dark in [false, true] {
            let a = accent(dark);
            let gap = (a.solid.luminance() - a.on_solid.luminance()).abs();
            assert!(
                gap > 0.5,
                "send arrow stands out on the solid (dark {dark}): {a:?}"
            );
            let gap = (a.subtle.luminance() - a.ink.luminance()).abs();
            assert!(
                gap > 0.5,
                "bubble text reads on the bubble (dark {dark}): {a:?}"
            );
        }
    }

    #[test]
    fn surfaces_are_warm_and_the_shell_sits_behind_the_panel() {
        for dark in [false, true] {
            let c = &kit(dark).c;
            assert!(
                c.bg_base.r >= c.bg_base.b,
                "warm grey leans red (dark {dark})"
            );
            let shell_deeper = c.bg_deep.luminance() < c.bg_base.luminance();
            assert!(
                shell_deeper,
                "the shell is darker than the panel (dark {dark})"
            );
        }
    }

    #[test]
    fn links_use_primary_ink_and_yellow_accent_underline() {
        for dark in [false, true] {
            let k = kit(dark);
            assert_eq!(k.role_color(rune_kit::TextRole::Link), k.c.text_base);
            let a = accent(dark);
            for line in [a.underline, a.underline_hover] {
                assert!(
                    line.r > line.g && line.g > line.b,
                    "link underline is warm yellow (dark {dark}): {line:?}"
                );
            }
        }
    }
}
