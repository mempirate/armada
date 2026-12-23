//! The secondary accent's colour: a preset or any hex code, the shades the app paints with it,
//! and where the choice is kept.

use std::path::PathBuf;
use std::sync::mpsc;

use rune::prefs::Prefs;
use rune::{AppHandle, Color, oklch_mapped};
use rune_kit::{Kit, KitExt};

use crate::AppState;

/// A named accent. `rgb` is the user's bubble in light mode; every other shade follows from it.
pub struct Preset {
    pub name: &'static str,
    pub family: &'static str,
    rgb: u32,
}

const fn preset(name: &'static str, family: &'static str, rgb: u32) -> Preset {
    Preset { name, family, rgb }
}

/// The presets, the default first, then around the colour wheel.
pub static PRESETS: [Preset; 20] = [
    preset("Apricot", "Orange", 0xfedcbb),
    preset("Tangerine", "Orange", 0xffcc99),
    preset("Peach", "Orange", 0xffd1ba),
    preset("Sand", "Orange", 0xf0d6c1),
    preset("Honey", "Yellow", 0xfee3a9),
    preset("Butter", "Yellow", 0xfbeeb2),
    preset("Cream", "Yellow", 0xf7eeca),
    preset("Citron", "Yellow", 0xf5f3ac),
    preset("Pistachio", "Green", 0xdcf0c4),
    preset("Sage", "Green", 0xd5e2d0),
    preset("Mint", "Green", 0xc8f2d9),
    preset("Seafoam", "Green", 0xb6e9dd),
    preset("Aqua", "Blue", 0xb8ecf3),
    preset("Sky", "Blue", 0xceebfe),
    preset("Cornflower", "Blue", 0xc3dafe),
    preset("Mist", "Blue", 0xd8e3ee),
    preset("Periwinkle", "Purple", 0xd2d5ff),
    preset("Lavender", "Purple", 0xe3d6fd),
    preset("Orchid", "Purple", 0xf2cff3),
    preset("Rose", "Pink", 0xfbd2de),
];

/// How light a bubble may be in light mode: dark enough to stand off the panel, light enough
/// for its text.
const LIGHTNESS: (f32, f32) = (0.88, 0.95);
/// The strongest a bubble's colour gets, so no accent turns shiny.
const MAX_CHROMA: f32 = 0.09;

/// The accent the user picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccentColor {
    /// One of [`PRESETS`], by index.
    Preset(usize),
    /// `0xRRGGBB`.
    Custom(u32),
}

impl Default for AccentColor {
    fn default() -> Self {
        AccentColor::Preset(0)
    }
}

impl AccentColor {
    /// `#rgb`, `#rrggbb` or `rrggbb`.
    pub fn from_hex(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#');
        let short = digits.is_some_and(|d| d.len() == 3);
        let digits = digits.unwrap_or(text);
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(digits, 16).ok()?;
        match digits.len() {
            6 => Some(AccentColor::Custom(value)),
            3 if short => {
                let [r, g, b] = [value >> 8, value >> 4 & 0xf, value & 0xf].map(|c| c * 0x11);
                Some(AccentColor::Custom(r << 16 | g << 8 | b))
            }
            _ => None,
        }
    }

    /// The accent [`Self::id`] names.
    pub fn from_id(id: &str) -> Option<Self> {
        PRESETS
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(id))
            .map(AccentColor::Preset)
            .or_else(|| Self::from_hex(id))
    }

    /// What settings and menus call it: `apricot`, or `#fedcbb`.
    pub fn id(self) -> String {
        self.name().to_lowercase()
    }

    pub fn name(self) -> String {
        match self {
            AccentColor::Preset(at) => PRESETS[at].name.to_owned(),
            AccentColor::Custom(rgb) => format!("#{rgb:06X}"),
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            AccentColor::Preset(at) => PRESETS[at].family,
            AccentColor::Custom(_) => "Custom",
        }
    }

    /// The shades of this accent for one appearance.
    pub fn shades(self, dark: bool) -> Accent {
        let rgb = match self {
            AccentColor::Preset(at) => PRESETS[at].rgb,
            AccentColor::Custom(rgb) => rgb,
        };
        let [l, a, b, _] = Color::srgb(rgb).to_oklab();
        let l = l.clamp(LIGHTNESS.0, LIGHTNESS.1);
        let h = b.atan2(a).to_degrees().rem_euclid(360.0);
        // The bubble, and the strength it really has: a screen can't show every hue as strong
        // this light, and the other shades go by what it shows.
        let bubble = oklch_mapped(l, a.hypot(b).min(MAX_CHROMA), h);
        let [_, a, b, _] = bubble.to_oklab();
        let c = a.hypot(b);
        // Lines are strong whatever the accent, but a grey one keeps grey lines.
        let line = |l, most: f32| oklch_mapped(l, (c * 3.5).min(most), h);
        if dark {
            let ink = oklch_mapped(0.93, c * 0.8, h);
            let subtle = oklch_mapped(0.336, c * 0.63, h);
            return Accent {
                color: self,
                selection: oklch_mapped(0.3, c * 0.46, h),
                subtle,
                border: oklch_mapped(0.46, c * 0.93, h),
                ink,
                solid: ink,
                solid_hover: oklch_mapped(0.961, c * 0.6, h),
                on_solid: subtle,
                underline: line(0.8, 0.13),
                underline_hover: line(0.87, 0.13),
            };
        }
        // Yellows and greens share a green-black ink: that dark, a yellow is a muddy brown.
        let ink_hue = if (75.0..150.0).contains(&h) { 137.0 } else { h };
        let ink = oklch_mapped(0.28, (c * 0.5).min(0.03), ink_hue);
        Accent {
            color: self,
            selection: oklch_mapped(l - 0.002, c * 0.8, h),
            subtle: bubble,
            border: oklch_mapped(l - 0.09, c * 1.28, h),
            ink,
            solid: ink,
            solid_hover: oklch_mapped(0.38, (c * 0.75).min(0.045), ink_hue),
            on_solid: bubble,
            underline: line(0.77, 0.15),
            underline_hover: line(0.66, 0.135),
        }
    }
}

/// The secondary accent: marks what the user did (their messages, the send button) and the
/// selected thread, apart from the kit's cobalt `text_accent`, which marks interaction
/// (matches, focus, progress). [`crate::theme::kit`] carries it.
#[derive(Clone, Copy, Debug)]
pub struct Accent {
    /// The colour these shades are of.
    pub color: AccentColor,
    /// The selected sidebar row.
    pub selection: Color,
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
    /// Link underline in the accent's hue.
    pub underline: Color,
    /// Link underline under the pointer.
    pub underline_hover: Color,
}

impl KitExt for Accent {
    fn derive(kit: &Kit) -> Self {
        AccentColor::default().shades(kit.dark)
    }
}

/// `ui.json`'s key for the accent.
const KEY: &str = "accent";

/// This app's settings, `$ARMADA_HOME/ui.json`.
fn settings_path() -> PathBuf {
    armada_proto::armada_home().join("ui.json")
}

/// The accent kept from last time, and a sender that keeps the ones picked from now on, saved
/// off the UI thread.
pub fn stored(handle: AppHandle<AppState>) -> (AccentColor, mpsc::Sender<AccentColor>) {
    let mut settings = Prefs::at(settings_path());
    let color = settings
        .get::<String>(KEY)
        .and_then(|id| AccentColor::from_id(&id))
        .unwrap_or_default();
    let (tx, rx) = mpsc::channel::<AccentColor>();
    std::thread::spawn(move || {
        for color in rx {
            if let Err(err) = settings.set(KEY, &color.id()) {
                handle.update(move |s, _| {
                    s.last_notice = Some(format!("Error: Couldn't save the accent color: {err}"));
                });
            }
        }
    });
    (color, tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_codes_parse_with_or_without_the_hash() {
        let custom = |rgb| Some(AccentColor::Custom(rgb));
        assert_eq!(AccentColor::from_hex("#fedcbb"), custom(0xfedcbb));
        assert_eq!(AccentColor::from_hex("FEDCBB"), custom(0xfedcbb));
        assert_eq!(AccentColor::from_hex("#1af"), custom(0x11aaff));
        for not in [
            "",
            "#",
            "fed",
            "#fedc",
            "#fedcbbaa",
            "+12345",
            "rose",
            "é12345",
        ] {
            assert_eq!(AccentColor::from_hex(not), None, "{not:?}");
        }
    }

    #[test]
    fn every_accent_is_found_by_its_id() {
        for at in 0..PRESETS.len() {
            let color = AccentColor::Preset(at);
            assert_eq!(AccentColor::from_id(&color.id()), Some(color));
        }
        let custom = AccentColor::Custom(0x0a0b0c);
        assert_eq!(AccentColor::from_id(&custom.id()), Some(custom));
        assert_eq!(AccentColor::from_id("chartreuse"), None);
    }

    #[test]
    fn text_reads_on_any_accent() {
        let presets = (0..PRESETS.len()).map(AccentColor::Preset);
        let extremes = [
            0x000000, 0xffffff, 0x808080, 0xff0000, 0x00ff00, 0x0000ff, 0xffff00, 0xff00ff,
            0x00ffff,
        ];
        for color in presets.chain(extremes.map(AccentColor::Custom)) {
            for dark in [false, true] {
                let a = color.shades(dark);
                for (on, under) in [(a.on_solid, a.solid), (a.ink, a.subtle)] {
                    let (hi, lo) = (on.luminance(), under.luminance());
                    let contrast = (hi.max(lo) + 0.05) / (hi.min(lo) + 0.05);
                    assert!(contrast > 7.0, "{} (dark {dark}): {contrast}", color.name());
                }
            }
        }
    }

    #[test]
    fn a_soft_hex_code_is_the_bubbles_colour_as_typed() {
        let a = AccentColor::Custom(0xfedcbb).shades(false);
        assert_eq!(a.subtle.hex(), "#fedcbbff");
    }
}
