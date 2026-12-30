//! Armada's look on top of the opencode kit: its warm palette, its icons, and harness marks in muted brand hues.

use std::cell::RefCell;
use std::rc::Rc;

use armada_proto::{HarnessKind, ModelProvider};
use rune::{Color, El, Icon, icon, row, text};
use rune_kit::{DialogMetrics, Kit, PopupRowMetrics};

use crate::accent::{Accent, AccentColor};
use crate::glyph;

/// The light palette, sampled from the reference screenshot (`image_1.png`): yellow-tinted warm
/// surfaces and cool near-black ink. The accent is the user's choice: see [`crate::accent`].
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
    /// Harness marks: each brand's hue, muted to sit in the palette (clay, sage, slate, ochre, violet).
    pub const MARK_CLAUDE: u32 = 0xc15f3c;
    pub const MARK_CODEX: u32 = 0x4f7d5a;
    pub const MARK_ANTIGRAVITY: u32 = 0x4f6a96;
    pub const MARK_PI: u32 = 0xa07a2c;
    pub const MARK_OPENROUTER: u32 = 0x675b9e;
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
    pub const MARK_CLAUDE: u32 = 0xe08a68;
    pub const MARK_CODEX: u32 = 0x86b08c;
    pub const MARK_ANTIGRAVITY: u32 = 0x8aa3cc;
    pub const MARK_PI: u32 = 0xd1ac5e;
    pub const MARK_OPENROUTER: u32 = 0xa195d6;
}

/// The opencode kit in Armada's colours, with OpenCode's 36 point search-list rows and its
/// 12 point dialog corners, carrying the accent `color`. The last one built is kept.
pub fn kit(dark: bool, color: AccentColor) -> Rc<Kit> {
    fn build(dark: bool, color: AccentColor) -> Kit {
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
            }};
        }
        if dark {
            paint!(dark);
        } else {
            paint!(light);
        }
        let accent = color.shades(dark);
        // The sidebar paints its selected row in `pressed`.
        k.c.pressed = accent.selection;
        k.set_ext(accent);
        k.glyph = glyph::kit_glyphs(k.glyph);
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
    thread_local! {
        static LAST: RefCell<Option<(bool, AccentColor, Rc<Kit>)>> = const { RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| match last {
        Some((d, c, k)) if (*d, *c) == (dark, color) => Rc::clone(k),
        _ => {
            let k = Rc::new(build(dark, color));
            *last = Some((dark, color, Rc::clone(&k)));
            k
        }
    })
}

/// The accent `k` carries.
pub fn accent(k: &Kit) -> Accent {
    *k.ext::<Accent>()
}

/// The display name of a model's or usage group's provider.
pub const fn provider_label(harness: HarnessKind, provider: ModelProvider) -> &'static str {
    match provider {
        ModelProvider::OpenRouter => "OpenRouter",
        ModelProvider::Native => harness.label(),
    }
}

/// The colour of a harness/provider mark: its brand's hue, muted to sit in Armada's palette.
fn harness_ink(harness: HarnessKind, provider: ModelProvider, dark: bool) -> Color {
    macro_rules! ink {
        ($p:ident) => {
            match provider {
                ModelProvider::OpenRouter => $p::MARK_OPENROUTER,
                ModelProvider::Native => match harness {
                    HarnessKind::Claude => $p::MARK_CLAUDE,
                    HarnessKind::Codex => $p::MARK_CODEX,
                    HarnessKind::Antigravity => $p::MARK_ANTIGRAVITY,
                    HarnessKind::Pi => $p::MARK_PI,
                    HarnessKind::LocalEcho => $p::TEXT_FAINT,
                },
            }
        };
    }
    Color::srgb(if dark { ink!(dark) } else { ink!(light) })
}

/// The provider mark of a harness/provider pair, when OpenCode has one.
pub fn provider_icon(harness: HarnessKind, provider: ModelProvider) -> Option<&'static Icon> {
    let name = match provider {
        ModelProvider::OpenRouter => "openrouter",
        ModelProvider::Native => match harness {
            HarnessKind::Claude => "anthropic",
            HarnessKind::Codex => "openai",
            HarnessKind::Antigravity => "google",
            HarnessKind::Pi | HarnessKind::LocalEcho => return None,
        },
    };
    rune_theme_opencode::provider_icons::named(name)
}

/// A harness/provider avatar, `size` points square: its provider mark (or initial) alone, in
/// the provider's ink, with no tile behind it.
pub fn harness_avatar(harness: HarnessKind, provider: ModelProvider, size: f32, k: &Kit) -> El {
    let ink = harness_ink(harness, provider, k.dark);
    let glyph = match provider_icon(harness, provider) {
        Some(mark) => icon(mark, (size * 0.86).round()).color(ink),
        None => {
            let initial = provider_label(harness, provider)
                .chars()
                .next()
                .unwrap_or('J')
                .to_string();
            text(initial).font(k.ty.small_medium).color(ink)
        }
    };
    row().size(size, size).center().a11y_hidden().child(glyph)
}

#[cfg(test)]
mod tests {
    use super::{accent, kit};
    use crate::accent::AccentColor;

    #[test]
    fn surfaces_are_warm_and_the_shell_sits_behind_the_panel() {
        for dark in [false, true] {
            let k = kit(dark, AccentColor::default());
            let c = &k.c;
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
    fn links_use_primary_ink_and_warm_accent_underline() {
        for dark in [false, true] {
            let k = kit(dark, AccentColor::default());
            assert_eq!(k.role_color(rune_kit::TextRole::Link), k.c.text_base);
            let a = accent(&k);
            for line in [a.underline, a.underline_hover] {
                assert!(
                    line.r > line.g && line.g > line.b,
                    "link underline is warm (dark {dark}): {line:?}"
                );
            }
        }
    }
}
