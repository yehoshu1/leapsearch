//! Application-wide color themes.
//!
//! Every built-in theme provides a light and a dark palette so the Color scheme
//! preference (System / Light / Dark) always has coherent surfaces, borders,
//! text and accents. The same palette drives both the Rune token theme used by
//! custom-drawn views and the shared anomaly-rune-ui kit used by menus,
//! dialogs, buttons, switches and Options.

use std::sync::OnceLock;

use anomaly_rune_ui::Paint;
use leapsearch_app::config::{ColorScheme, THEME_IDS};
use rune::tok;
use rune::{Color, Cx};

/// Resolved semantic colors for one theme appearance.
#[derive(Clone, Copy, Debug)]
pub struct PaletteColors {
    pub bg: Color,
    pub deep: Color,
    pub card: Color,
    pub surface: Color,
    pub surface_hi: Color,
    pub border: Color,
    pub border_strong: Color,
    pub text: Color,
    pub muted: Color,
    pub faint: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub selection_bg: Color,
    pub hover: Color,
    pub press: Color,
    pub contrast_bg: Color,
    pub contrast_fg: Color,
    pub knob: Color,
}

#[derive(Clone, Copy)]
struct BaseColors {
    bg: Color,
    card: Color,
    surface: Color,
    border: Color,
    text: Color,
    muted: Color,
    accent: Color,
}

fn base(
    bg: u32,
    card: u32,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
) -> BaseColors {
    BaseColors {
        bg: Color::srgb(bg),
        card: Color::srgb(card),
        surface: Color::srgb(surface),
        border: Color::srgb(border),
        text: Color::srgb(text),
        muted: Color::srgb(muted),
        accent: Color::srgb(accent),
    }
}

/// WCAG relative luminance for colors stored in linear light.
pub(crate) fn relative_luminance(color: Color) -> f32 {
    0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b
}

/// WCAG contrast ratio between two linear-light colors.
pub(crate) fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Picks the preferred ink when it stays readable on `background`, otherwise
/// the higher-contrast of pure white and pure black.
pub(crate) fn readable_text_on(background: Color, preferred: Color) -> Color {
    if contrast_ratio(preferred, background) >= 4.5 {
        preferred
    } else if contrast_ratio(Color::WHITE, background) >= contrast_ratio(Color::BLACK, background) {
        Color::WHITE
    } else {
        Color::BLACK
    }
}

fn ensure_contrast(color: Color, background: Color, toward: Color, target: f32) -> Color {
    let mut step = 0.0_f32;
    while contrast_ratio(color, background) < target && step < 0.95 {
        step += 0.07;
        let candidate = color.mix(toward, step);
        if contrast_ratio(candidate, background) >= target {
            return candidate;
        }
    }
    color.mix(toward, step.min(0.95))
}

/// Soft accent-tinted selection surface that stays visibly distinct from the
/// page while keeping body text readable when possible.
fn selection_bg_for(bg: Color, accent: Color, text: Color) -> Color {
    let mut step = 0.12_f32;
    while step <= 0.96 {
        let candidate = bg.mix(accent, step);
        if contrast_ratio(candidate, bg) >= 1.3 && contrast_ratio(text, candidate) >= 4.5 {
            return candidate;
        }
        step += 0.02;
        if step > 0.60 && contrast_ratio(candidate, bg) >= 1.3 {
            return candidate;
        }
    }
    bg.mix(accent, 0.60)
}

fn finish_dark(b: BaseColors) -> PaletteColors {
    PaletteColors {
        bg: b.bg,
        deep: b.bg.mix(Color::BLACK, 0.18),
        card: b.card,
        surface: b.surface,
        surface_hi: b.surface.mix(b.text, 0.06),
        border: b.border,
        border_strong: b.border.mix(b.text, 0.14),
        text: b.text,
        muted: b.muted,
        faint: b.muted.mix(b.bg, 0.38),
        accent: ensure_contrast(b.accent, b.bg, b.text, 3.0),
        accent_text: ensure_contrast(b.accent, b.bg, b.text, 4.5),
        selection_bg: selection_bg_for(b.bg, b.accent, b.text),
        hover: Color::WHITE.alpha(0.06),
        press: Color::WHITE.alpha(0.11),
        contrast_bg: Color::srgb(0xf5f6fc),
        contrast_fg: Color::srgb(0x11121a),
        knob: Color::WHITE,
    }
}

fn finish_light(b: BaseColors) -> PaletteColors {
    PaletteColors {
        bg: b.bg,
        deep: b.bg.mix(Color::BLACK, 0.035),
        card: b.card,
        surface: b.surface,
        surface_hi: b.surface.mix(b.text, 0.05),
        border: b.border,
        border_strong: b.border.mix(b.text, 0.14),
        text: b.text,
        muted: b.muted,
        faint: b.muted.mix(b.bg, 0.38),
        accent: ensure_contrast(b.accent, b.bg, b.text, 3.0),
        accent_text: ensure_contrast(b.accent, b.bg, b.text, 4.5),
        selection_bg: selection_bg_for(b.bg, b.accent, b.text),
        hover: Color::BLACK.alpha(0.05),
        press: Color::BLACK.alpha(0.09),
        contrast_bg: Color::srgb(0x1f2330),
        contrast_fg: Color::srgb(0xf7f8fc),
        knob: Color::WHITE,
    }
}

fn auto_light(d: &PaletteColors) -> PaletteColors {
    finish_light(BaseColors {
        bg: Color::srgb(0xf7f7fb).mix(d.accent, 0.035),
        card: Color::srgb(0xffffff),
        surface: Color::srgb(0xeff0f6).mix(d.accent, 0.05),
        border: Color::srgb(0xd8dae7).mix(d.accent, 0.06),
        text: Color::srgb(0x202231),
        muted: Color::srgb(0x62667b),
        accent: d.accent.mix(Color::BLACK, 0.28),
    })
}

fn auto_dark(l: &PaletteColors) -> PaletteColors {
    finish_dark(BaseColors {
        bg: Color::srgb(0x171821).mix(l.accent, 0.05),
        card: Color::srgb(0x20222e).mix(l.accent, 0.04),
        surface: Color::srgb(0x2a2d3c).mix(l.accent, 0.06),
        border: Color::srgb(0x363a4c),
        text: Color::srgb(0xe9ebf5),
        muted: Color::srgb(0xa0a4ba),
        accent: l.accent.mix(Color::WHITE, 0.18),
    })
}

/// Static description of one named theme.
#[derive(Clone, Copy)]
pub struct ThemeSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: PaletteColors,
    pub light: PaletteColors,
}

fn dark_theme(id: &'static str, name: &'static str, b: BaseColors) -> ThemeSpec {
    let dark = finish_dark(b);
    let light = auto_light(&dark);
    ThemeSpec {
        id,
        name,
        dark,
        light,
    }
}

fn light_theme(id: &'static str, name: &'static str, b: BaseColors) -> ThemeSpec {
    let light = finish_light(b);
    let dark = auto_dark(&light);
    ThemeSpec {
        id,
        name,
        dark,
        light,
    }
}

fn dual_theme(
    id: &'static str,
    name: &'static str,
    dark: BaseColors,
    light: BaseColors,
) -> ThemeSpec {
    ThemeSpec {
        id,
        name,
        dark: finish_dark(dark),
        light: finish_light(light),
    }
}

fn build_catalog() -> Vec<ThemeSpec> {
    vec![
        dual_theme(
            "opencode",
            "OpenCode",
            base(
                0x1b1c26, 0x232432, 0x2d2e3d, 0x303144, 0xe9eaf3, 0xa3a5b8, 0x8c9cff,
            ),
            base(
                0xf7f7fa, 0xffffff, 0xeeeef5, 0xdcdde8, 0x1c1e2b, 0x6d7085, 0x5b6ee1,
            ),
        ),
        light_theme(
            "alabaster",
            "Alabaster",
            base(
                0xf6f5f1, 0xfbfaf8, 0xefede8, 0xd9d6ce, 0x2d2b26, 0x6f6a60, 0x7a5af8,
            ),
        ),
        dark_theme(
            "amoled",
            "AMOLED",
            base(
                0x000000, 0x0b0b0e, 0x16161b, 0x26262e, 0xf2f2f5, 0xa0a0ac, 0x8c9cff,
            ),
        ),
        dark_theme(
            "aura",
            "Aura",
            base(
                0x15141b, 0x1d1c26, 0x282635, 0x34314a, 0xedecee, 0xa8a4b8, 0xa277ff,
            ),
        ),
        dark_theme(
            "ayu",
            "Ayu",
            base(
                0x0b0e14, 0x11151f, 0x1b202b, 0x273040, 0xbfbdb6, 0x7f8a9e, 0xffb454,
            ),
        ),
        dark_theme(
            "carbonfox",
            "Carbonfox",
            base(
                0x161616, 0x1e1e1e, 0x282828, 0x343434, 0xf2f4f8, 0xa4a8b0, 0x78a9ff,
            ),
        ),
        dual_theme(
            "catppuccin",
            "Catppuccin",
            base(
                0x1e1e2e, 0x292a3e, 0x313244, 0x45475a, 0xcdd6f4, 0xa6adc8, 0xcba6f7,
            ),
            base(
                0xeff1f5, 0xffffff, 0xe6e9ef, 0xccd0da, 0x4c4f69, 0x6c6f85, 0x8839ef,
            ),
        ),
        dark_theme(
            "catppuccin-frappe",
            "Catppuccin Frappe",
            base(
                0x303446, 0x393d52, 0x414559, 0x51576d, 0xc6d0f5, 0xa5adce, 0xca9ee6,
            ),
        ),
        dark_theme(
            "catppuccin-macchiato",
            "Catppuccin Macchiato",
            base(
                0x24273a, 0x2d3047, 0x363a4f, 0x494d64, 0xcad3f5, 0xa5adcb, 0xc6a0f6,
            ),
        ),
        dark_theme(
            "cobalt2",
            "Cobalt2",
            base(
                0x193549, 0x152c40, 0x1f3f59, 0x2d5675, 0xffffff, 0xa2b8c9, 0xffc600,
            ),
        ),
        dark_theme(
            "cursor",
            "Cursor",
            base(
                0x141414, 0x1c1c1c, 0x262626, 0x333333, 0xe8e8e8, 0x9b9b9b, 0x6f9bff,
            ),
        ),
        dark_theme(
            "dracula",
            "Dracula",
            base(
                0x282a36, 0x222430, 0x343746, 0x44475a, 0xf8f8f2, 0xa9adc1, 0xbd93f9,
            ),
        ),
        dark_theme(
            "everforest",
            "Everforest",
            base(
                0x2f383e, 0x272e33, 0x374247, 0x475258, 0xd3c6aa, 0x9da9a0, 0xa7c080,
            ),
        ),
        light_theme(
            "github",
            "GitHub",
            base(
                0xf6f8fa, 0xffffff, 0xeaeef2, 0xd0d7de, 0x1f2328, 0x656d76, 0x0969da,
            ),
        ),
        dual_theme(
            "gruvbox",
            "Gruvbox",
            base(
                0x282828, 0x32302f, 0x3c3836, 0x504945, 0xebdbb2, 0xa89984, 0xfabd2f,
            ),
            base(
                0xfbf1c7, 0xfffbef, 0xf2e5bc, 0xbdae93, 0x3c3836, 0x665c54, 0xb57614,
            ),
        ),
        dark_theme(
            "kanagawa",
            "Kanagawa",
            base(
                0x1f1f28, 0x2a2a37, 0x363646, 0x54546d, 0xdcd7ba, 0x9a9baf, 0x7e9cd8,
            ),
        ),
        dark_theme(
            "material",
            "Material",
            base(
                0x212121, 0x2b2b2b, 0x333333, 0x444444, 0xe0e0e0, 0xa0a0a0, 0x2196f3,
            ),
        ),
        dark_theme(
            "monokai",
            "Monokai",
            base(
                0x272822, 0x2e2f28, 0x3e3d32, 0x49483e, 0xf8f8f2, 0xa6a28c, 0xae81ff,
            ),
        ),
        dark_theme(
            "nord",
            "Nord",
            base(
                0x2e3440, 0x3b4252, 0x434c5e, 0x4c566a, 0xeceff4, 0xa3acba, 0x88c0d0,
            ),
        ),
        dark_theme(
            "one-dark",
            "One Dark",
            base(
                0x282c34, 0x21252b, 0x2c313a, 0x3e4451, 0xabb2bf, 0x7f848e, 0x61afef,
            ),
        ),
        light_theme(
            "one-light",
            "One Light",
            base(
                0xfafafa, 0xffffff, 0xf0f0f1, 0xd3d3d4, 0x383a42, 0x696c77, 0x4078f2,
            ),
        ),
        dual_theme(
            "rose-pine",
            "Rosé Pine",
            base(
                0x191724, 0x1f1d2e, 0x26233a, 0x403d52, 0xe0def4, 0x908caa, 0xc4a7e7,
            ),
            base(
                0xfaf4ed, 0xfffaf3, 0xf2e9e1, 0xdfdad9, 0x575279, 0x797593, 0x907aa9,
            ),
        ),
        dual_theme(
            "solarized",
            "Solarized",
            base(
                0x002b36, 0x073642, 0x0b3b48, 0x586e75, 0xeee8d5, 0x93a1a1, 0x268bd2,
            ),
            base(
                0xfdf6e3, 0xfffbf0, 0xeee8d5, 0xd3cbb7, 0x586e75, 0x839496, 0x268bd2,
            ),
        ),
        dark_theme(
            "synthwave84",
            "Synthwave '84",
            base(
                0x241b2f, 0x2b223a, 0x342b49, 0x49516d, 0xf4eee4, 0xb39bd3, 0xff7edb,
            ),
        ),
        dark_theme(
            "tokyonight",
            "Tokyo Night",
            base(
                0x1a1b26, 0x24283b, 0x292e42, 0x3b4261, 0xc0caf5, 0x9aa5ce, 0x7aa2f7,
            ),
        ),
        dark_theme(
            "vesper",
            "Vesper",
            base(
                0x101010, 0x191919, 0x232323, 0x333333, 0xfffef2, 0xa0a0a0, 0xffc799,
            ),
        ),
        dark_theme(
            "zenburn",
            "Zenburn",
            base(
                0x3f3f3f, 0x4a4a4a, 0x555555, 0x6f6f6f, 0xdcdccc, 0x9fafaf, 0xf0dfaf,
            ),
        ),
    ]
}

/// Built-in theme catalog in picker order.
pub fn catalog() -> &'static [ThemeSpec] {
    static CATALOG: OnceLock<Vec<ThemeSpec>> = OnceLock::new();
    CATALOG.get_or_init(build_catalog)
}

/// Finds a theme by id, falling back to the built-in OpenCode theme.
pub fn theme_spec(id: &str) -> &'static ThemeSpec {
    let entries = catalog();
    entries
        .iter()
        .find(|theme| theme.id == id)
        .unwrap_or(&entries[0])
}

/// Resolves the user's Color scheme preference against the system appearance.
pub fn resolve_dark(scheme: ColorScheme, system_dark: bool) -> bool {
    match scheme {
        ColorScheme::System => system_dark,
        ColorScheme::Light => false,
        ColorScheme::Dark => true,
    }
}

/// Returns the palette for a theme in the requested appearance.
pub fn palette(theme_id: &str, dark: bool) -> PaletteColors {
    let spec = theme_spec(theme_id);
    if dark { spec.dark } else { spec.light }
}

/// Builds the Rune token theme used by custom-painted UI regions.
pub fn tok_theme(theme_id: &str, dark: bool) -> tok::Theme {
    let p = palette(theme_id, dark);
    let mut theme = tok::theme(dark);
    theme.bg = p.bg;
    theme.card = p.card;
    theme.card_border = p.border;
    theme.text = p.text;
    theme.text_secondary = p.muted;
    theme.separator = if dark {
        p.text.alpha(0.08)
    } else {
        p.text.alpha(0.10)
    };
    theme.control_track = p.selection_bg;
    theme.control_off = if dark {
        p.text.alpha(0.10)
    } else {
        Color::BLACK.alpha(0.12)
    };
    theme.indicator = p.accent_text;
    theme.knob = p.knob;
    theme.hover = p.hover;
    theme.press = p.press;
    theme
}

fn apply_kit_palette(kit: &mut rune_kit::Kit, p: &PaletteColors, dark: bool) {
    let c = &mut kit.c;
    let border_muted = if dark {
        p.text.alpha(0.12)
    } else {
        Color::BLACK.alpha(0.10)
    };
    let border_base = if dark {
        p.text.alpha(0.18)
    } else {
        Color::BLACK.alpha(0.15)
    };
    let contrast_hover = if dark {
        Color::BLACK.alpha(0.12)
    } else {
        Color::WHITE.alpha(0.14)
    };
    let contrast_pressed = if dark {
        Color::BLACK.alpha(0.20)
    } else {
        Color::WHITE.alpha(0.22)
    };

    c.page = p.bg;
    c.bg_base = p.bg;
    c.bg_deep = p.deep;
    c.layer_01 = p.card;
    c.layer_02 = p.surface;
    c.layer_03 = p.surface_hi;
    c.layer_04 = p.surface_hi.mix(p.accent, 0.05);
    c.bg_inverse = p.contrast_bg;
    c.bg_contrast = p.contrast_bg;
    c.bg_button_neutral = if dark {
        Color::WHITE.alpha(0.09)
    } else {
        p.border.alpha(0.55)
    };
    c.bg_icon_button_contrast = p.contrast_bg;
    c.bg_accent = p.accent;
    c.submit_fg = p.contrast_fg;
    c.submit_icon = p.contrast_fg;

    c.text_base = p.text;
    c.text_muted = p.muted;
    c.text_faint = p.faint;
    c.text_inverse = p.contrast_fg;
    c.text_contrast = p.contrast_fg;
    c.text_accent = p.accent_text;

    c.icon_base = p.text.mix(p.muted, 0.22);
    c.icon_muted = p.muted;
    c.icon_faint = p.faint;
    c.icon_inverse = p.contrast_fg;
    c.icon_contrast = p.contrast_fg;
    c.icon_accent = p.accent_text;

    c.border_muted = border_muted;
    c.border_base = border_base;
    c.border_strong = p.border_strong;
    c.border_focus = p.accent_text;

    c.hover = p.hover;
    c.pressed = p.press;
    c.contrast_hover = contrast_hover;
    c.contrast_pressed = contrast_pressed;
    c.scrim = if dark {
        Color::BLACK.alpha(0.55)
    } else {
        Color::BLACK.alpha(0.32)
    };
    c.knob = p.knob;
    c.knob_on = p.knob;

    c.surface_base = p.card;
    c.surface_weak = p.surface;
    c.surface_hover = p.surface_hi;
    c.surface_raised = p.card;
    c.surface_raised_base = p.card;
    c.surface_raised_hover = p.surface;
    c.surface_float = p.card;
    c.surface_disabled = p.surface;
    c.border_weak = border_base;
    c.border_hover = p.border_strong;
    c.border_active = p.accent;
    c.border_disabled = border_muted;
    c.text_strong = p.text;
    c.text_weak = p.muted;
    c.text_invert_strong = p.contrast_fg;
    c.icon_weaker = p.faint;
    c.std_border = border_base;
    c.std_icon = p.muted;
    c.std_icon_invert = p.contrast_fg;
    c.std_icon_strong = p.accent;
    c.std_text = p.text;
}

/// Returns the cached anomaly-rune-ui kit for a theme appearance.
pub fn themed_kit(theme_id: &str, dark: bool) -> &'static rune_kit::Kit {
    static KITS: OnceLock<Vec<OnceLock<rune_kit::Kit>>> = OnceLock::new();
    let kits = KITS.get_or_init(|| (0..THEME_IDS.len() * 2).map(|_| OnceLock::new()).collect());
    let index = THEME_IDS.iter().position(|id| *id == theme_id).unwrap_or(0);
    kits[index * 2 + usize::from(dark)].get_or_init(|| {
        let mut kit = anomaly_rune_ui::theme::build(dark, anomaly_rune_ui::DensityProfile::Utility);
        let p = palette(theme_id, dark);
        apply_kit_palette(&mut kit, &p, dark);
        kit
    })
}

/// Builds a themed Paint for shared components, preserving responsive layout
/// and reduced-motion state read from the context.
pub fn themed_paint<S>(
    cx: &Cx<S>,
    theme_id: &str,
    scheme: ColorScheme,
    profile: anomaly_rune_ui::DensityProfile,
) -> (bool, Paint) {
    let dark = resolve_dark(scheme, cx.system_dark());
    let mut paint = Paint::from_cx(cx, Some(dark), profile);
    paint.k = themed_kit(theme_id, dark);
    (dark, paint)
}

/// Swatch colors rendered in the theme picker: background, surface, accent, text.
pub fn swatch_colors(theme_id: &str, dark: bool) -> [Color; 4] {
    let p = palette(theme_id, dark);
    [p.bg, p.surface, p.accent, p.text]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color) -> f32 {
        0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b
    }

    fn contrast(a: Color, b: Color) -> f32 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn every_theme_and_scheme_has_readable_selection_contrast() {
        for spec in catalog() {
            for (dark, label) in [(true, "dark"), (false, "light")] {
                let p = if dark { spec.dark } else { spec.light };
                let text = contrast(p.text, p.bg);
                let selection_fg = readable_text_on(p.selection_bg, p.text);
                let selection_text = contrast(selection_fg, p.selection_bg);
                let selection_distinction = contrast(p.selection_bg, p.bg);
                assert!(
                    text >= 4.5,
                    "{} {label}: base text contrast {text:.2}",
                    spec.id
                );
                assert!(
                    selection_text >= 4.5,
                    "{} {label}: selection text contrast {selection_text:.2}",
                    spec.id
                );
                assert!(
                    selection_distinction >= 1.25,
                    "{} {label}: selection distinction {selection_distinction:.2}",
                    spec.id
                );
                let t = tok_theme(spec.id, dark);
                assert_eq!(t.control_track, p.selection_bg);
                // Solid selection: readable ink against the tinted fill.
                assert!(
                    contrast(readable_text_on(t.control_track, t.text), t.control_track) >= 4.5
                );
                // Blend selection: still readable and visibly distinct from the page.
                let blend = t.control_track.mix(t.bg, 0.45);
                assert!(
                    contrast(readable_text_on(blend, t.text), blend) >= 4.5,
                    "{} {label}: blended selection text",
                    spec.id
                );
                assert!(
                    contrast(blend, t.bg) >= 1.1,
                    "{} {label}: blended selection distinction",
                    spec.id
                );
                // Outlined selection: text stays on the page background and the
                // accent ring remains visible.
                assert!(contrast(t.text, t.bg) >= 4.5);
                assert!(
                    contrast(t.indicator, t.bg) >= 2.0,
                    "{} {label}: selection outline contrast {:.2}",
                    spec.id,
                    contrast(t.indicator, t.bg)
                );
            }
        }
    }
}
