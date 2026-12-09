//! Lumos GPUI dark theme tokens and palette helpers.
//!
//! Strictly adheres to the Lumos OLED dark palette specification:
//! - Canvas: `#0B0B0D`
//! - Elevated Cards: `#141418`
//! - 1px Borders: `#24242B`
//! - Warm Amber accent (temperature indicator): `#F5A623`
//! - Cool Sky accent (temperature indicator): `#7CC4FA`

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::gpui::{App, Hsla, px, rgb};

/// `#0B0B0D` — root OLED-friendly flyout background.
pub fn bg_canvas() -> Hsla {
    rgb(0x0B0B0D).into()
}

/// `#141418` — elevated card and panel surface.
pub fn bg_card() -> Hsla {
    rgb(0x141418).into()
}

/// `#1B1B22` — subtle interactive pill / hover fill.
pub fn bg_elevated() -> Hsla {
    rgb(0x1B1B22).into()
}

/// `#23232C` — pressed / selected neutral surface.
pub fn bg_active_surface() -> Hsla {
    rgb(0x23232C).into()
}

/// `#32323D` — pressed shade one step above [`bg_active_surface`] for buttons
/// resting on [`bg_elevated`] (their hover shade is `bg_active_surface`, so
/// the pressed shade must sit one step higher again). Same hex as
/// [`border_strong`]: the next existing step of the palette, not a new color.
pub fn bg_pressed_surface() -> Hsla {
    rgb(0x32323D).into()
}

/// `#24242B` — subtle 1px hairline border.
pub fn border_hairline() -> Hsla {
    rgb(0x24242B).into()
}

/// `#32323D` — stronger border for active/selected pills.
pub fn border_strong() -> Hsla {
    rgb(0x32323D).into()
}

/// `#F4F4F6` — high-contrast primary foreground text.
pub fn text_primary() -> Hsla {
    rgb(0xF4F4F6).into()
}

/// `#A1A1AA` — secondary labels and metadata.
pub fn text_secondary() -> Hsla {
    rgb(0xA1A1AA).into()
}

/// `#71717A` — muted helper captions and disabled hints.
pub fn text_muted() -> Hsla {
    rgb(0x71717A).into()
}

/// `#F5A623` — warm amber accent (strictly for warm temperature & sunset indicators).
pub fn accent_warm() -> Hsla {
    rgb(0xF5A623).into()
}

/// `accent_warm` lightened one step — hover shade for the warm-accent unlock
/// button, whose base is already the saturated accent (no neutral ladder step
/// applies). Pressed shade is [`accent_warm_active`], one further step up.
pub fn accent_warm_hover() -> Hsla {
    lighten(accent_warm(), 0.07)
}

/// `accent_warm` lightened two steps — pressed (`active`) shade for the
/// warm-accent unlock button. Strictly lighter than [`accent_warm_hover`]
/// so press never paints the hover color (#20).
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

/// `(rest, hover, active)` shade triple for neutral buttons resting on
/// [`bg_elevated`]: hover steps up to [`bg_active_surface`] and press
/// brightens one further step to [`bg_pressed_surface`], so
/// `rest < hover < active` in lightness and press never paints the
/// hover color (ADR-0008). This is the single encoding of the resting
/// pairings used by the pill / icon / chip / subtle variant helpers.
#[must_use]
pub fn resting_shade_triple() -> (Hsla, Hsla, Hsla) {
    (bg_elevated(), bg_active_surface(), bg_pressed_surface())
}

/// `(rest, hover, active)` shade triple for neutral buttons resting on
/// [`bg_active_surface`] (selected / toggled-on): hover steps *down* to
/// [`bg_elevated`] and press returns to the rest shade; the accent
/// border carries selected-vs-hovered, but press still differs from
/// hover. Kept distinct from [`resting_shade_triple`] so selected
/// buttons keep their exact current colors.
#[must_use]
pub fn selected_shade_triple() -> (Hsla, Hsla, Hsla) {
    (bg_active_surface(), bg_elevated(), bg_active_surface())
}

/// `(rest, hover, active)` shade triple for the warm-accent unlock
/// button, built from the computed [`accent_warm`] press shades:
/// `rest < hover < active` in lightness.
#[must_use]
pub fn accent_warm_shade_triple() -> (Hsla, Hsla, Hsla) {
    (accent_warm(), accent_warm_hover(), accent_warm_active())
}

/// `#7CC4FA` — cool sky accent (strictly for cool temperature & daylight/auto indicators).
pub fn accent_cool() -> Hsla {
    rgb(0x7CC4FA).into()
}

/// `#4ADE80` — active status indicator dot.
pub fn status_green() -> Hsla {
    rgb(0x4ADE80).into()
}

/// `#F87171` — warning / error / HDR / gamma-lock alert color.
pub fn status_alert() -> Hsla {
    rgb(0xF87171).into()
}

/// Returns the temperature accent strictly honoring warm amber (`#F5A623`) vs cool sky (`#7CC4FA`).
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

/// Initializes `gpui-component` theme colors to the Lumos dark palette.
pub fn apply_lumos_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.background = bg_canvas();
        theme.foreground = text_primary();
        theme.popover = bg_card();
        theme.popover_foreground = text_primary();
        theme.primary = accent_cool();
        theme.primary_foreground = rgb(0x09090B).into();
        theme.secondary = bg_elevated();
        theme.secondary_foreground = text_primary();
        theme.muted = bg_elevated();
        theme.muted_foreground = text_secondary();
        theme.accent = bg_active_surface();
        theme.accent_foreground = text_primary();
        theme.danger = status_alert();
        theme.danger_foreground = text_primary();
        theme.border = border_hairline();
        theme.input = border_strong();
        theme.ring = accent_cool();
        theme.title_bar = bg_card();
        theme.title_bar_border = border_hairline();
        theme.window_border = border_hairline();
        theme.radius = px(8.0);
        theme.radius_lg = px(10.0);

        let tokens = theme.semantic_tokens();
        theme.apply_semantic_tokens(&tokens);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Press-shade ordering lock (#20): on every neutral variant the pressed
    /// (`active`) shade sits strictly one step above the `hover` shade on the
    /// surface ladder below, so press can never collapse back to hover.
    /// The sidebar pairs are (`bg_elevated`, `bg_active_surface`); variants
    /// resting on `bg_elevated` use (`bg_active_surface`, `bg_pressed_surface`)
    /// so their hover still lightens from rest.
    #[test]
    fn neutral_surface_ladder_steps_hover_to_active() {
        assert!(bg_canvas().l < bg_card().l);
        assert!(bg_card().l < bg_elevated().l);
        assert!(bg_elevated().l < bg_active_surface().l);
        assert!(bg_active_surface().l < bg_pressed_surface().l);
    }

    #[test]
    fn accent_warm_press_shades_step_above_base() {
        assert!(accent_warm().l < accent_warm_hover().l);
        assert!(accent_warm_hover().l < accent_warm_active().l);
    }

    /// Shade-pair seam lock (#20): every resting triple steps
    /// rest < hover < active in lightness (press brightens one step
    /// past hover), and hover never collapses to the pressed shade.
    #[test]
    fn resting_shade_triples_step_rest_hover_active() {
        for (rest, hover, active) in [resting_shade_triple(), accent_warm_shade_triple()] {
            assert!(
                rest.l < hover.l,
                "rest {rest:?} must be darker than hover {hover:?}"
            );
            assert!(
                hover.l < active.l,
                "hover {hover:?} must be darker than active {active:?}"
            );
            assert_ne!(hover, active);
            assert_ne!(hover.l, active.l);
        }
    }

    /// The selected triple is the documented exception: it rests on
    /// `bg_active_surface`, steps *down* to hover, and press returns
    /// to the rest shade — but press must still differ from hover so
    /// the active state is never painted with the hover color.
    #[test]
    fn selected_shade_triple_press_differs_from_hover() {
        let (rest, hover, active) = selected_shade_triple();
        assert_ne!(hover, active);
        assert_ne!(hover.l, active.l);
        assert!(hover.l < rest.l);
        assert_eq!(active.l, rest.l);
    }
}
