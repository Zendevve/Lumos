//! Lumos GPUI design-system tokens (DESIGN.md sections 8–9).
//!
//! Two modes, one component logic: the token helpers below resolve through
//! the active [`ThemeMode`] internally, so existing call sites keep working
//! unchanged while the palette flips with the Windows app appearance.
//! [`apply_lumos_theme`] seeds the gpui-component `Theme` from the same
//! token set; [`watch_window_appearance`] re-applies it when a window
//! reports an appearance change.
//!
//! Dark palette (DESIGN.md §8, charcoal):
//! - Canvas: `#0B0B0D`
//! - Elevated Cards: `#141418`
//! - 1px Borders: `#24242B`
//! - Warm Amber accent (temperature indicator): `#F5A623`
//! - Cool Sky accent (temperature indicator): `#7CC4FA`
//!
//! Light palette (DESIGN.md §8, warm off-white):
//! - Canvas: `#FAF8F4`
//! - Elevated Cards: `#FFFFFF`
//! - 1px Borders: `#E6E1D8`
//! - Warm accent, darkened for light-mode contrast: `#B45309`
//! - Cool accent, darkened for light-mode contrast: `#0369A1`

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::gpui::{
    App, Context, FontFeatures, Hsla, Pixels, Subscription, Window, WindowAppearance, px, rgb,
};

/// Process-wide active theme mode, kept in sync by [`apply_lumos_theme`]
/// and the window appearance observers. Defaults to dark, the historical
/// palette, until the first [`apply_lumos_theme`] call resolves the OS
/// appearance. `0` = dark, `1` = light.
static ACTIVE_MODE: AtomicU8 = AtomicU8::new(0);

/// The theme mode a window appearance resolves to. Vibrant appearances
/// follow the same rule as their plain counterparts.
#[must_use]
pub fn resolve_mode(appearance: WindowAppearance) -> ThemeMode {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
    }
}

/// The currently active theme mode, as last applied.
#[must_use]
pub fn current_mode() -> ThemeMode {
    if ACTIVE_MODE.load(Ordering::Relaxed) == 1 {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    }
}

fn set_active_mode(mode: ThemeMode) {
    ACTIVE_MODE.store(u8::from(mode == ThemeMode::Light), Ordering::Relaxed);
}

/// The system appearance resolved to a theme mode. When no global `Theme`
/// exists yet, this is the OS reading (`App::window_appearance`); once a
/// theme has been applied, the applied mode wins so a stale OS read cannot
/// resurrect a previous palette. This is what token helpers resolve through.
#[must_use]
pub fn active_mode(cx: &App) -> ThemeMode {
    cx.try_global::<Theme>()
        .map_or_else(|| resolve_mode(cx.window_appearance()), |theme| theme.mode)
}

macro_rules! palette_token {
    ($name:ident, $field:ident, $doc:expr) => {
        #[doc = $doc]
        #[must_use]
        pub fn $name() -> Hsla {
            palette_for(current_mode()).$field
        }
    };
}

palette_token!(
    bg_canvas,
    canvas,
    "`#0B0B0D` (dark) / `#FAF8F4` (light) — root flyout and dashboard canvas."
);
palette_token!(
    bg_card,
    card,
    "`#141418` (dark) / `#FFFFFF` (light) — elevated card and panel surface."
);
palette_token!(
    bg_elevated,
    elevated,
    "`#1B1B22` (dark) / `#F0EDE7` (light) — subtle interactive pill / hover fill."
);
palette_token!(
    bg_active_surface,
    active_surface,
    "`#23232C` (dark) / `#E3DED5` (light) — pressed / selected neutral surface."
);
palette_token!(
    bg_pressed_surface,
    pressed_surface,
    "`#32323D` (dark) / `#D6CFC2` (light) — pressed shade one step above \
     [`bg_active_surface`] for buttons resting on [`bg_elevated`]. Same hex \
     as [`border_strong`] in dark mode: the next existing step of the \
     palette, not a new color."
);
palette_token!(
    border_hairline,
    hairline,
    "`#24242B` (dark) / `#E6E1D8` (light) — subtle 1px hairline border."
);
palette_token!(
    border_strong,
    strong,
    "`#32323D` (dark) / `#C9C1B2` (light) — stronger border for active/selected pills."
);
palette_token!(
    text_primary,
    text_primary,
    "`#F4F4F6` (dark) / `#1C1A17` (light) — high-contrast primary foreground text."
);
palette_token!(
    text_secondary,
    text_secondary,
    "`#A1A1AA` (dark) / `#6B665E` (light) — secondary labels and metadata."
);
palette_token!(
    text_muted,
    text_muted,
    "`#71717A` (dark) / `#8A857C` (light) — muted helper captions and disabled hints."
);
palette_token!(
    accent_warm,
    warm,
    "`#F5A623` (dark) / `#B45309` (light) — warm amber accent (strictly for \
     warm temperature & sunset indicators)."
);
palette_token!(
    accent_cool,
    cool,
    "`#7CC4FA` (dark) / `#0369A1` (light) — cool sky accent (strictly for \
     cool temperature & daylight/auto indicators)."
);
palette_token!(
    status_green,
    green,
    "`#4ADE80` (dark) / `#15803D` (light) — active status indicator dot."
);
palette_token!(
    status_alert,
    alert,
    "`#F87171` (dark) / `#B91C1C` (light) — warning / error / HDR / gamma-lock alert color."
);
palette_token!(
    channel_green,
    channel_green,
    "`#4ADE80` (dark) / `#15803D` (light) — green channel swatch for tint and \
     RGB-gain rows. Same hex as [`status_green`]; the dedicated field keeps \
     channel identity independent of status semantics."
);
palette_token!(
    channel_blue,
    channel_blue,
    "`#60A5FA` (dark) / `#1D4ED8` (light) — blue channel swatch for tint and \
     RGB-gain rows; darkened in light mode for the same contrast floor the \
     other tokens keep."
);

/// Swatch color for one calibration channel row (#106): tint channel
/// sliders and RGB-gain sliders share the same channel identity so a
/// channel reads the same color in both sections. `0` = red (reuses the
/// alert hue, which is the palette's red), `1` = green, `2` = blue, any
/// other index (e.g. the contrast row) = the cool accent. All resolve
/// through the active mode, so channel colors darken/lighten with the
/// palette instead of staying fixed-hex.
#[must_use]
pub fn channel_color(channel: usize) -> Hsla {
    match channel {
        0 => status_alert(),
        1 => channel_green(),
        2 => channel_blue(),
        _ => accent_cool(),
    }
}

/// `accent_warm` lightened one step — hover shade for the warm-accent unlock
/// button, whose base is already the saturated accent (no neutral ladder step
/// applies). Pressed shade is [`accent_warm_active`], one further step up.
#[must_use]
pub fn accent_warm_hover() -> Hsla {
    lighten(accent_warm(), 0.07)
}

/// `accent_warm` lightened two steps — pressed (`active`) shade for the
/// warm-accent unlock button. Strictly lighter than [`accent_warm_hover`]
/// so press never paints the hover color (#20).
#[must_use]
pub fn accent_warm_active() -> Hsla {
    lighten(accent_warm(), 0.14)
}

fn lighten(color: Hsla, delta: f32) -> Hsla {
    Hsla {
        h: color.h,
        s: color.s,
        l: (color.l + delta).min(0.85),
        a: color.a,
    }
}

/// Returns the temperature accent strictly honoring warm amber vs cool sky,
/// blended near 6500K daylight neutral.
#[must_use]
pub fn kelvin_indicator_color(kelvin: u16) -> Hsla {
    if kelvin <= 5800 {
        accent_warm()
    } else if kelvin >= 6600 {
        accent_cool()
    } else {
        // Gentle blend near 6500K daylight neutral.
        let t = (f32::from(kelvin) - 5800.0) / 800.0;
        let warm = accent_warm();
        let cool = accent_cool();
        Hsla {
            h: warm.h + (cool.h - warm.h) * t,
            s: warm.s + (cool.s - warm.s) * t,
            l: warm.l + (cool.l - warm.l) * t,
            a: 1.0,
        }
    }
}

// Explicit-mode variants of the palette, for tests and for
// `apply_lumos_theme` (which must seed the palette it just selected, not
// the one a stale global still holds).

fn palette_for(mode: ThemeMode) -> Palette {
    if mode == ThemeMode::Light {
        Palette {
            canvas: rgb(0xFAF8F4).into(),
            card: rgb(0xFFFFFF).into(),
            elevated: rgb(0xF0EDE7).into(),
            active_surface: rgb(0xE3DED5).into(),
            pressed_surface: rgb(0xD6CFC2).into(),
            hairline: rgb(0xE6E1D8).into(),
            strong: rgb(0xC9C1B2).into(),
            text_primary: rgb(0x1C1A17).into(),
            text_secondary: rgb(0x6B665E).into(),
            text_muted: rgb(0x8A857C).into(),
            warm: rgb(0xB45309).into(),
            cool: rgb(0x0369A1).into(),
            green: rgb(0x15803D).into(),
            alert: rgb(0xB91C1C).into(),
            channel_green: rgb(0x15803D).into(),
            channel_blue: rgb(0x1D4ED8).into(),
            primary_foreground: rgb(0xFFFFFF).into(),
            danger_foreground: rgb(0xFFFFFF).into(),
        }
    } else {
        Palette {
            canvas: rgb(0x0B0B0D).into(),
            card: rgb(0x141418).into(),
            elevated: rgb(0x1B1B22).into(),
            active_surface: rgb(0x23232C).into(),
            pressed_surface: rgb(0x32323D).into(),
            hairline: rgb(0x24242B).into(),
            strong: rgb(0x32323D).into(),
            text_primary: rgb(0xF4F4F6).into(),
            text_secondary: rgb(0xA1A1AA).into(),
            text_muted: rgb(0x71717A).into(),
            warm: rgb(0xF5A623).into(),
            cool: rgb(0x7CC4FA).into(),
            green: rgb(0x4ADE80).into(),
            alert: rgb(0xF87171).into(),
            channel_green: rgb(0x4ADE80).into(),
            channel_blue: rgb(0x60A5FA).into(),
            primary_foreground: rgb(0x09090B).into(),
            danger_foreground: rgb(0xF4F4F6).into(),
        }
    }
}

// Some fields (warm, green, text_muted) are only read by the palette tests;
// keep them in one place so `apply_lumos_theme` and tests share one source.
#[allow(dead_code)]
struct Palette {
    canvas: Hsla,
    card: Hsla,
    elevated: Hsla,
    active_surface: Hsla,
    pressed_surface: Hsla,
    hairline: Hsla,
    strong: Hsla,
    text_primary: Hsla,
    text_secondary: Hsla,
    text_muted: Hsla,
    warm: Hsla,
    cool: Hsla,
    green: Hsla,
    alert: Hsla,
    channel_green: Hsla,
    channel_blue: Hsla,
    primary_foreground: Hsla,
    danger_foreground: Hsla,
}

/// WCAG relative luminance of an sRGB color, in `[0, 1]`.
#[must_use]
pub fn relative_luminance(color: Hsla) -> f32 {
    let (r, g, b) = hsla_to_rgb(color);
    fn linearize(c: f32) -> f32 {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

/// WCAG contrast ratio between two colors, in `[1, 21]`.
#[must_use]
pub fn contrast_ratio(foreground: Hsla, background: Hsla) -> f32 {
    let (hi, lo) = {
        let f = relative_luminance(foreground);
        let b = relative_luminance(background);
        if f >= b { (f, b) } else { (b, f) }
    };
    (hi + 0.05) / (lo + 0.05)
}

fn hsla_to_rgb(color: Hsla) -> (f32, f32, f32) {
    // Standard HSL→RGB conversion; alpha is ignored (all tokens are opaque).
    let (h, s, l) = (color.h.rem_euclid(1.0), color.s, color.l);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
    let (r, g, b) = match (h * 6.0).floor() as i32 % 6 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    (r + m, g + m, b + m)
}

/// The surface ladder for `mode`, lightest to heaviest step in dark mode,
/// heaviest to lightest in light mode (where "pressed" darkens).
#[cfg(test)]
fn surface_ladder(mode: ThemeMode) -> (Hsla, Hsla, Hsla, Hsla, Hsla) {
    let p = palette_for(mode);
    (
        p.canvas,
        p.card,
        p.elevated,
        p.active_surface,
        p.pressed_surface,
    )
}

// Shade triples for the button variants. Each keeps the ADR-0008 press
// ordering (rest < hover < active in lightness, press never paints the
// hover color) in both modes; in light mode the ladder runs dark-ward, so
// "brighter" is expressed against the mode's ladder direction.

/// `(rest, hover, active)` for neutral buttons resting on the elevated
/// surface. In dark mode hover steps up to `bg_active_surface` and press
/// brightens one further step to `bg_pressed_surface`. In light mode the
/// ladder descends, so hover darkens to `bg_active_surface` and press
/// darkens one further step to `bg_pressed_surface` — the direction
/// follows the ladder, and the invariant ADR-0008 locks is that press
/// always steps one shade past hover and never paints the hover color.
#[must_use]
pub fn resting_shade_triple() -> (Hsla, Hsla, Hsla) {
    let p = palette_for(current_mode());
    (p.elevated, p.active_surface, p.pressed_surface)
}

/// `(rest, hover, active)` for neutral buttons resting on the active
/// surface (selected / toggled-on): hover steps back toward the elevated
/// shade and press returns to the rest shade; the accent border carries
/// selected-vs-hovered, but press still differs from hover.
#[must_use]
pub fn selected_shade_triple() -> (Hsla, Hsla, Hsla) {
    let p = palette_for(current_mode());
    (p.active_surface, p.elevated, p.active_surface)
}

/// `(rest, hover, active)` for the warm-accent unlock button, built from
/// the computed [`accent_warm`] press shades: `rest < hover < active` in
/// lightness.
#[must_use]
pub fn accent_warm_shade_triple() -> (Hsla, Hsla, Hsla) {
    (accent_warm(), accent_warm_hover(), accent_warm_active())
}

/// Warning-pattern surface for the HDR setup banner: an alert-tinted
/// fill (low alpha over the active surface) with a full-strength
/// [`status_alert`] border and icon, so the banner reads as a warning
/// in both modes without relying on hue alone — the icon and text
/// carry the meaning. Returns `(fill, border)`; the caller pairs it
/// with the TriangleAlert icon and message text.
#[must_use]
pub fn warning_surface() -> (Hsla, Hsla) {
    (
        bg_active_surface().blend(status_alert().alpha(0.18)),
        status_alert(),
    )
}

/// Success counterpart of [`warning_surface`] for inline confirmations:
/// a green-tinted fill with a full-strength [`status_green`] border,
/// paired with the caller's message text and an icon so the state does
/// not rely on hue alone.
#[must_use]
pub fn ok_surface() -> (Hsla, Hsla) {
    (
        bg_active_surface().blend(status_green().alpha(0.18)),
        status_green(),
    )
}

/// `(rest, hover, active)` for a button resting on a card surface — e.g.
/// the HDR setup banner's action, whose banner fill already sits on the
/// active surface, so the button rests one step below it (`bg_card`)
/// and steps up through `bg_elevated` to `bg_active_surface`. Dark mode
/// brightens; light mode descends along the same ladder.
#[must_use]
pub fn card_shade_triple() -> (Hsla, Hsla, Hsla) {
    let p = palette_for(current_mode());
    (p.card, p.elevated, p.active_surface)
}

/// Radius tokens (DESIGN.md §9): small controls 8–10px, navigation and
/// medium cards 10–14px, large panels 16–20px, pills fully rounded.
#[must_use]
pub const fn radius_small() -> Pixels {
    px(8.0)
}
#[must_use]
pub const fn radius_control() -> Pixels {
    px(10.0)
}
#[must_use]
pub const fn radius_card() -> Pixels {
    px(12.0)
}
#[must_use]
pub const fn radius_panel() -> Pixels {
    px(16.0)
}

#[must_use]
pub const fn radius_pill() -> Pixels {
    px(999.0)
}

/// Spacing tokens (DESIGN.md §9): the 4px base scale.
#[must_use]
pub const fn space_4() -> Pixels {
    px(4.0)
}
#[must_use]
pub const fn space_8() -> Pixels {
    px(8.0)
}
#[must_use]
pub const fn space_12() -> Pixels {
    px(12.0)
}
#[must_use]
pub const fn space_16() -> Pixels {
    px(16.0)
}
#[must_use]
pub const fn space_24() -> Pixels {
    px(24.0)
}
#[must_use]
pub const fn space_32() -> Pixels {
    px(32.0)
}

/// Typography scale (DESIGN.md §9): product identity 20–26px, page title
/// 18–22px, primary text 14–16px, section label 11–12px, metadata 12–13px.
#[must_use]
pub const fn type_product() -> Pixels {
    px(22.0)
}
#[must_use]
pub const fn type_title() -> Pixels {
    px(20.0)
}
#[must_use]
pub const fn type_body() -> Pixels {
    px(15.0)
}
#[must_use]
pub const fn type_section_label() -> Pixels {
    px(12.0)
}
#[must_use]
pub const fn type_metadata() -> Pixels {
    px(13.0)
}

/// OpenType `tnum` for numeric readouts (slider values, kelvin/brightness
/// percentages): equal-width digits keep the value from shifting as it
/// changes, per DESIGN.md §3 "use tabular numerals for counts, metrics,
/// dates, and times where alignment matters". One shared `Arc` so every
/// call site clones cheaply; attach with `.font_features(tabular_figures())`.
#[must_use]
pub fn tabular_figures() -> FontFeatures {
    static FEATURES: LazyLock<FontFeatures> =
        LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)])));
    FEATURES.clone()
}

/// Registers a window appearance observer that re-applies the Lumos theme
/// when the OS appearance changes (live re-theming, no Lumos config key).
/// The returned subscription must be kept alive for as long as the window
/// is open; both window constructors store it with their other
/// subscriptions. No-ops when the resolved mode is already applied.
pub fn watch_window_appearance<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
) -> Subscription {
    cx.observe_window_appearance(window, |_view, window, cx| {
        let mode = resolve_mode(window.appearance());
        if active_mode(cx) != mode {
            apply_lumos_theme_with_mode(mode, cx);
        }
    })
}

/// Seeds the gpui-component theme from the palette for `cx`'s current
/// appearance and records it as the active mode for the token helpers.
/// Call once at startup; [`watch_window_appearance`] re-calls it on change
/// with the window's appearance, which may differ from the app's under a
/// per-window appearance override.
pub fn apply_lumos_theme(cx: &mut App) {
    apply_lumos_theme_with_mode(resolve_mode(cx.window_appearance()), cx);
}

fn apply_lumos_theme_with_mode(mode: ThemeMode, cx: &mut App) {
    set_active_mode(mode);
    let p = palette_for(mode);
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        theme.background = p.canvas;
        theme.foreground = p.text_primary;
        theme.popover = p.card;
        theme.popover_foreground = p.text_primary;
        theme.primary = p.cool;
        theme.primary_foreground = p.primary_foreground;
        theme.secondary = p.elevated;
        theme.secondary_foreground = p.text_primary;
        theme.muted = p.elevated;
        theme.muted_foreground = p.text_secondary;
        theme.accent = p.active_surface;
        theme.accent_foreground = p.text_primary;
        theme.danger = p.alert;
        theme.danger_foreground = p.danger_foreground;
        theme.border = p.hairline;
        theme.input = p.strong;
        theme.ring = p.cool;
        theme.title_bar = p.card;
        theme.title_bar_border = p.hairline;
        theme.window_border = p.hairline;
        theme.radius = radius_control();
        theme.radius_lg = radius_panel();
        theme.font_size = type_body();

        let tokens = theme.semantic_tokens();
        theme.apply_semantic_tokens(&tokens);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn both_modes() -> [ThemeMode; 2] {
        [ThemeMode::Dark, ThemeMode::Light]
    }

    #[test]
    fn resolve_mode_maps_every_appearance_to_its_mode() {
        assert_eq!(resolve_mode(WindowAppearance::Dark), ThemeMode::Dark);
        assert_eq!(resolve_mode(WindowAppearance::VibrantDark), ThemeMode::Dark);
        assert_eq!(resolve_mode(WindowAppearance::Light), ThemeMode::Light);
        assert_eq!(
            resolve_mode(WindowAppearance::VibrantLight),
            ThemeMode::Light
        );
    }

    #[test]
    fn light_and_dark_palettes_are_distinct_and_complete() {
        for mode in both_modes() {
            let p = palette_for(mode);
            // Every token is a real, opaque color.
            for token in [
                p.canvas,
                p.card,
                p.elevated,
                p.active_surface,
                p.pressed_surface,
                p.hairline,
                p.strong,
                p.text_primary,
                p.text_secondary,
                p.text_muted,
                p.warm,
                p.cool,
                p.green,
                p.alert,
            ] {
                assert!(token.a == 1.0, "{mode:?} token not opaque: {token:?}");
            }
            // Light and dark palettes must not collapse into one another.
            let other = palette_for(if mode == ThemeMode::Dark {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            });
            assert_ne!(p.canvas, other.canvas);
            assert_ne!(p.text_primary, other.text_primary);
        }
    }

    #[test]
    fn surface_ladder_is_strictly_ordered_in_both_modes() {
        for mode in both_modes() {
            let (canvas, card, elevated, active, pressed) = surface_ladder(mode);
            if mode == ThemeMode::Dark {
                assert!(canvas.l < card.l);
                assert!(card.l < elevated.l);
                assert!(elevated.l < active.l);
                assert!(active.l < pressed.l);
            } else {
                // Light mode: the card is the brightest step (elevated
                // above the canvas), then the ladder descends toward
                // pressed.
                assert!(canvas.l < card.l);
                assert!(card.l > elevated.l);
                assert!(elevated.l > active.l);
                assert!(active.l > pressed.l);
            }
        }
    }

    #[test]
    fn text_contrast_meets_wcag_aa_in_both_modes() {
        for mode in both_modes() {
            let p = palette_for(mode);
            // Primary text on canvas and card surfaces: AA normal text.
            assert!(
                contrast_ratio(p.text_primary, p.canvas) >= 4.5,
                "{mode:?} primary text on canvas"
            );
            assert!(
                contrast_ratio(p.text_primary, p.card) >= 4.5,
                "{mode:?} primary text on card"
            );
            // Secondary text: AA normal text on canvas and card.
            assert!(
                contrast_ratio(p.text_secondary, p.canvas) >= 4.5,
                "{mode:?} secondary text on canvas"
            );
            assert!(
                contrast_ratio(p.text_secondary, p.card) >= 4.5,
                "{mode:?} secondary text on card"
            );
            // Muted text is non-essential metadata: AA large-text floor.
            assert!(
                contrast_ratio(p.text_muted, p.canvas) >= 3.0,
                "{mode:?} muted text on canvas"
            );
            assert!(
                contrast_ratio(p.text_muted, p.card) >= 3.0,
                "{mode:?} muted text on card"
            );
            // Semantic accents are used for text and dots alike.
            assert!(
                contrast_ratio(p.warm, p.canvas) >= 3.0,
                "{mode:?} warm accent on canvas"
            );
            assert!(
                contrast_ratio(p.cool, p.canvas) >= 3.0,
                "{mode:?} cool accent on canvas"
            );
            assert!(
                contrast_ratio(p.alert, p.canvas) >= 3.0,
                "{mode:?} alert on canvas"
            );
            assert!(
                contrast_ratio(p.green, p.canvas) >= 3.0,
                "{mode:?} green on canvas"
            );
        }
    }

    #[test]
    fn light_mode_text_is_dark_and_dark_mode_text_is_light() {
        // Sanity guard against a palette inversion bug in either mode.
        assert!(palette_for(ThemeMode::Dark).text_primary.l > 0.9);
        assert!(palette_for(ThemeMode::Light).text_primary.l < 0.2);
        assert!(palette_for(ThemeMode::Dark).canvas.l < 0.1);
        assert!(palette_for(ThemeMode::Light).canvas.l > 0.9);
    }

    #[test]
    fn radius_and_spacing_scales_match_design_md() {
        assert!(radius_small().as_f32() < radius_control().as_f32());
        assert!(radius_control().as_f32() < radius_card().as_f32());
        assert!(radius_card().as_f32() < radius_panel().as_f32());
        assert!(radius_panel().as_f32() < radius_pill().as_f32());
        assert_eq!(space_4().as_f32(), 4.0);
        assert_eq!(space_8().as_f32(), 8.0);
        assert_eq!(space_12().as_f32(), 12.0);
        assert_eq!(space_16().as_f32(), 16.0);
        assert_eq!(space_24().as_f32(), 24.0);
        assert_eq!(space_32().as_f32(), 32.0);
        assert!(type_product().as_f32() >= 20.0 && type_product().as_f32() <= 26.0);
        assert!(type_title().as_f32() >= 18.0 && type_title().as_f32() <= 22.0);
        assert!(type_body().as_f32() >= 14.0 && type_body().as_f32() <= 16.0);
        assert!(type_section_label().as_f32() >= 11.0 && type_section_label().as_f32() <= 12.0);
        assert!(type_metadata().as_f32() >= 12.0 && type_metadata().as_f32() <= 13.0);
    }

    #[test]
    fn warning_fill_is_alert_tinted_active_surface_in_both_modes() {
        // The warning fill is the active surface blended toward the
        // alert color at low alpha: it must stay strictly between the
        // active surface and the alert token in lightness (tinted, not
        // filled), stay opaque, and the border must be the alert token.
        for mode in both_modes() {
            let p = palette_for(mode);
            let fill = p.active_surface.blend(p.alert.alpha(0.18));
            assert_eq!(fill.a, 1.0);
            assert!(
                (p.active_surface.l < fill.l && fill.l < p.alert.l)
                    || (p.active_surface.l > fill.l && fill.l > p.alert.l),
                "{mode:?}: fill {fill:?} must sit between active {:?} and alert {:?}",
                p.active_surface,
                p.alert
            );
        }
        let (fill, border) = warning_surface();
        assert_eq!(border, status_alert());
        assert_eq!(fill.a, 1.0);
    }

    #[test]
    fn card_shade_triple_steps_through_the_ladder() {
        // Rest (card) to hover (elevated) to press (active) must step
        // strictly along the ladder in both modes, and press must differ
        // from hover — the same invariant the resting triple locks.
        for mode in both_modes() {
            let p = palette_for(mode);
            let (rest, hover, active) = (p.card, p.elevated, p.active_surface);
            if mode == ThemeMode::Dark {
                assert!(rest.l < hover.l, "{mode:?} card rest vs hover");
                assert!(hover.l < active.l, "{mode:?} card hover vs active");
            } else {
                assert!(rest.l > hover.l, "{mode:?} card rest vs hover");
                assert!(hover.l > active.l, "{mode:?} card hover vs active");
            }
            assert_ne!(hover, active);
            assert_ne!(hover.l, active.l);
        }
        let (rest, hover, active) = card_shade_triple();
        assert_ne!(hover, active);
        assert_ne!(hover.l, active.l);
        let _ = rest;
    }

    #[test]
    fn accent_warm_press_shades_step_above_base() {
        // The warm-accent ladder is computed from the active mode's warm
        // token; assert the ordering in both modes explicitly.
        for mode in both_modes() {
            let p = palette_for(mode);
            let hover = lighten(p.warm, 0.07);
            let active = lighten(p.warm, 0.14);
            assert!(p.warm.l < hover.l, "{mode:?} warm hover");
            assert!(hover.l < active.l, "{mode:?} warm active");
        }
    }

    /// Shade-pair seam lock (#20, ADR-0008): every resting triple steps
    /// one shade past the next in ladder order (press never paints the
    /// hover color). Dark mode brightens rest < hover < active; light mode
    /// descends rest > hover > active along the same ladder. The direction
    /// follows the ladder; the invariant is the step, not the direction.
    #[test]
    fn resting_shade_triples_step_rest_hover_active() {
        for mode in both_modes() {
            let p = palette_for(mode);
            let (rest, hover, active) = (p.elevated, p.active_surface, p.pressed_surface);
            if mode == ThemeMode::Dark {
                assert!(rest.l < hover.l, "dark rest {rest:?} vs hover {hover:?}");
                assert!(
                    hover.l < active.l,
                    "dark hover {hover:?} vs active {active:?}"
                );
            } else {
                assert!(rest.l > hover.l, "light rest {rest:?} vs hover {hover:?}");
                assert!(
                    hover.l > active.l,
                    "light hover {hover:?} vs active {active:?}"
                );
            }
            assert_ne!(hover, active);
            assert_ne!(hover.l, active.l);
        }
        // The warm-accent triple steps strictly in lightness in both modes.
        for mode in both_modes() {
            let p = palette_for(mode);
            let (rest, hover, active) = (p.warm, lighten(p.warm, 0.07), lighten(p.warm, 0.14));
            assert!(rest.l < hover.l, "{mode:?} warm rest vs hover");
            assert!(hover.l < active.l, "{mode:?} warm hover vs active");
            assert_ne!(hover, active);
        }
    }

    #[test]
    fn tabular_figures_enables_tnum() {
        let features = tabular_figures();
        assert_eq!(features.tag_value_list(), &[("tnum".to_owned(), 1)]);
    }

    /// The selected triple is the documented exception: it rests on the
    /// active surface, steps back toward the elevated shade on hover, and
    /// press returns to the rest shade — but press must still differ from
    /// hover so the active state is never painted with the hover color.
    #[test]
    fn selected_shade_triple_press_differs_from_hover() {
        for mode in both_modes() {
            let p = palette_for(mode);
            let (rest, hover, active) = (p.active_surface, p.elevated, p.active_surface);
            assert_ne!(hover, active);
            assert_ne!(hover.l, active.l);
            if mode == ThemeMode::Dark {
                assert!(hover.l < rest.l);
            } else {
                assert!(hover.l > rest.l);
            }
            assert_eq!(active.l, rest.l);
        }
    }
}
