# Component mapping: DESIGN.md tokens → `lumos-ui` surfaces

Hand-off reference for Phase 4.6 surface tickets (#100–#108). The token
module is `crates/lumos-ui/src/theme.rs`; this document records which
token each surface uses so restyling is a lookup, not a re-derivation.
Foundation: #99. Source of truth: `DESIGN.md` §§8–9.

## How tokens resolve

Every color helper (`bg_canvas`, `text_primary`, `accent_warm`, …) takes
no arguments and resolves through the active `ThemeMode` internally.
Mode is set once at startup from the Windows app appearance
(`App::window_appearance`) and re-applied live via a window appearance
observer on each opened window. There is no Lumos config key for theme
mode, and no surface should branch on mode itself — use the helpers.

- `theme::apply_lumos_theme(cx)` — seeds the gpui-component `Theme`
  (background, foreground, popover, primary, secondary, muted, accent,
  danger, border, input, ring, title bar, window border, `radius`,
  `radius_lg`, `font_size`) from the same palette the helpers read.
- `theme::watch_window_appearance(window, cx)` — live re-theme on OS
  appearance change; stored with each window's other subscriptions.
- `theme::resolve_mode(WindowAppearance)` — appearance → `ThemeMode`.
- `palette_for(ThemeMode)` (private, in `theme.rs`) — the single palette
  definition both modes read; the public helpers and `apply_lumos_theme`
  both go through it, so a token tweak lands everywhere at once.

## Palettes

| Role | Dark (charcoal) | Light (warm off-white) |
|---|---|---|
| Canvas | `#0B0B0D` | `#FAF8F4` |
| Card / popover | `#141418` | `#FFFFFF` |
| Elevated (rest) | `#1B1B22` | `#F0EDE7` |
| Active / selected | `#23232C` | `#E3DED5` |
| Pressed | `#32323D` | `#D6CFC2` |
| Hairline border | `#24242B` | `#E6E1D8` |
| Strong border | `#32323D` | `#C9C1B2` |
| Text primary | `#F4F4F6` | `#1C1A17` |
| Text secondary | `#A1A1AA` | `#6B665E` |
| Text muted | `#71717A` | `#8A857C` |
| Accent warm | `#F5A623` | `#B45309` |
| Accent cool | `#7CC4FA` | `#0369A1` |
| Status green | `#4ADE80` | `#15803D` |
| Status alert | `#F87171` | `#B91C1C` |

Accent luminance is mode-adjusted so both modes pass the same contrast
floors (text ≥ 4.5:1 on canvas/card; accents and muted ≥ 3:1 on canvas).
Verified by `theme::tests::text_contrast_meets_wcag_aa_in_both_modes`.

## Surface ladder and press ordering (ADR-0008)

Neutral buttons use shade triples; press never paints the hover color.
The invariant ADR-0008 locks is that press steps one shade past hover;
the *direction* follows the mode's ladder (brightening in dark, darkening
in light), which is why #99's tests assert the ordering per mode.

- `theme::resting_shade_triple()` — `(bg_elevated, bg_active_surface,
  bg_pressed_surface)`; in light mode the ladder descends, so hover and
  press darken instead of brightening.
- `theme::selected_shade_triple()` — `(bg_active_surface, bg_elevated,
  bg_active_surface)`: hover steps back toward elevated, press returns
  to rest; the accent border carries selected-vs-hovered.
- `theme::accent_warm_shade_triple()` — warm accent lightened one step
  for hover, two for press.

The existing helpers already consume these — do not re-derive shades
inline: `pill_button_variant` and `icon_surface_variant` (lib.rs),
`chip_variant` and `subtle_btn_variant` (settings.rs).

## Radius, spacing, typography (DESIGN.md §9)

| Token | Value | Use |
|---|---|---|
| `radius_small()` | 8px | Small controls |
| `radius_control()` | 10px | Buttons, inputs (also `Theme::radius`) |
| `radius_card()` | 12px | Navigation rows, medium cards |
| `radius_panel()` | 16px | Large panels (also `Theme::radius_lg`) |
| `radius_pill()` | 999px | Pill controls |
| `space_4()` | 4px | Icon gaps, tight internal spacing |
| `space_8()` | 8px | Compact component spacing |
| `space_12()` | 12px | Row and control padding |
| `space_16()` | 16px | Standard card padding |
| `space_24()` | 24px | Section spacing |
| `space_32()` | 32px | Major content separation |
| `type_product()` | 22px | Product identity |
| `type_title()` | 20px | Page / panel title |
| `type_body()` | 15px | Primary interface text |
| `type_section_label()` | 12px | Section labels |
| `type_metadata()` | 13px | Metadata (tabular numerals) |

Surface tickets should migrate their literal `px(...)` values to these
tokens where the value matches; keep non-token values literal.

## Surface map

| Surface | Ticket | Tokens it consumes |
|---|---|---|
| Flyout chrome (header, status chips, monitor switcher, HDR banner, footer) | #100 | `bg_card`, `border_hairline`, `text_primary`/`text_secondary`/`text_muted`, `accent_warm`/`accent_cool`, `status_*`, `kelvin_indicator_color`, `cap_badge`, `radius_card`, `space_12`/`space_16` |
| Flyout controls (sliders, values, presets row) | #101 | `bg_elevated`, `bg_active_surface`, `border_strong`, `pill_button_variant`, `type_body`, `type_metadata` |
| Settings drawer (schedule mode, coordinates, rules) | #102 | `chip_variant`, `subtle_btn_variant`, `accent_warm_shade_triple`, `space_16`, `radius_card` |
| Dashboard shell (frame, header status, sidebar nav, profile footer, toast) | #103 | `bg_canvas`, `bg_card`, `pill_button_variant` (sidebar rows), `text_*`, `type_product`/`type_title`, `space_24`/`space_32` |
| Schedule tab (structured layout, curve canvas, inline errors) | #104 | `accent_warm`/`accent_cool`, `status_alert` (inline errors), `bg_elevated`, `type_section_label`, `space_24` |
| Displays tab (monitor cards, identity rows) | #105 | `bg_card`, `border_hairline`, `type_body`/`type_metadata`, `radius_card`, `space_16` |
| Displays tab (calibration, tint channels, RGB gain) | #106 | `bg_elevated`, `bg_active_surface`, `accent_*`, `slider_with_wheel`, `space_12` |
| Profiles & Apps tab (profiles card, editor, app rules, notices) | #107 | `bg_card`, `pill_button_variant`, `cap_badge`, `status_*`, `type_section_label`, `space_16` |
| Hotkeys & System tab (hotkey rows, capture states, system settings) | #108 | `icon_surface_variant`, `bg_elevated`, `border_strong`, `type_metadata` |
| Accessibility / checklist validation | #109 | All of the above, verified in both modes |

## Rules for surface tickets

- Color only through `theme::` helpers; no raw hex literals in view code.
- Status is never color alone: pair `status_*` dots with text or an icon.
- Cards only for grouped workflows, summaries, or previews; whitespace
  and section headers define the rest of the layout.
- Active navigation uses `selected_shade_triple` (tonal fill), inactive
  rows use `resting_shade_triple` and stay quiet.
- Light and dark share component logic: if a surface needs a mode branch,
  the token is missing — add it to `theme.rs` instead.
