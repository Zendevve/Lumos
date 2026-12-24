# DESIGN.md §10 Checklist Validation — Phase 4.6 (#109)

Validated against `feat/phase46-design-system` tip `bc9a954` (integration of
#99–#108), on branch `feat/phase46-109-accessibility`. `DESIGN.md` is
untracked at the repo root; its §10 contains **11** checklist items (the
#109 ticket body said 10 — the count here follows the document).

Scope note: `--ui` cannot launch on this machine (DXGI `0x887A002D`,
pre-existing). All manual light/dark and keyboard-only walkthroughs are
therefore recorded **blocked-by-environment** below with the headless
evidence that substitutes for them. Nothing is marked verified by a
walkthrough that did not happen.

## Summary

| # | §10 item (short) | Status | Evidence |
|---|---|---|---|
| 1 | Product identity clear, not dominating | Verified (headless) | `type_product` 22px, header `Lumos` + secondary monitor label (`crates/lumos-ui/src/lib.rs:1375-1388`); `theme.rs:719` `radius_and_spacing_scales_match_design_md` |
| 2 | Navigation grouped, active location obvious | Verified (headless) | `DashboardTab::GROUPS` (`dashboard.rs:127-141`); test `sidebar_nav_groups_cover_every_tab_once_in_order` (dashboard.rs:5219); active row = accent border + active surface (`pill_button_variant`) |
| 3 | Spacing and alignment consistent | Verified (headless) | 1,075 `theme::` token uses in `lumos-ui`; raw `px()` only for icon gaps/dots; `surface_ladder_is_strictly_ordered_in_both_modes` |
| 4 | Cards used selectively, not around everything | Verified (headless) | Nav groups separated by whitespace, not cards (`dashboard.rs:2173` comment); `card_shade_triple_steps_through_the_ladder` |
| 5 | Typography hierarchy, no excessive sizes/weights | Verified (headless) | §9 scale enforced: `radius_and_spacing_scales_match_design_md` (theme.rs:719) |
| 6 | Color communicates state, not decoration | Verified (headless) | Status dots always paired with text (see §6 below); accents reserved per `theme.rs:138-145` docs |
| 7 | Light and dark share component logic | Verified (headless) | Single `palette_for(mode)` + token helpers resolve through active mode (`theme.rs:41-67`); `light_and_dark_palettes_are_distinct_and_complete`, `text_contrast_meets_wcag_aa_in_both_modes` |
| 8 | Counts, dates, metrics align cleanly | Verified (headless) | `tabular_figures()` / `tnum` at all numeric readouts (`dashboard.rs:1908,3285,4783`; `displays_tab.rs:3705`); test `tabular_figures_enables_tnum` |
| 9 | Interactive controls: clear states, adequate hit areas | Verified (headless) + blocked manual | Focus ring defaults on, never disabled (see §9); shade-step hover/active triples tested. Keyboard-only walkthrough: **blocked** |
| 10 | Usable when sidebar collapses / viewport narrows | Fixed (#109) + blocked manual | Collapsible sidebar implemented this ticket (see §10); `window_min_size` 720×480 (`app_state.rs:1010`, `MIN_DASHBOARD_WINDOW_*` in `lumos-core/src/config.rs:142-145`). Narrow walkthrough: **blocked** |
| 11 | Coherent product workspace | Verified (headless) + blocked manual | Single shell: header + grouped sidebar + scrollable content (`dashboard.rs:4516-4575`); visual confirmation: **blocked** |

## §6 — Status is never communicated by color alone

Audit of every status dot in `lumos-ui` (grep `size(px(6.0))` / `size(px(7.0))`
for `.bg(...)`):

| Site | Dot | Paired non-color signal |
|---|---|---|
| `dashboard.rs:1867` (header status pill) | `dot_color` | Adjacent `pill_text` label in the same pill |
| `dashboard.rs:2210` (sidebar footer) | `status_dot` | Sibling `Lumos` / workspace-label text (now hidden together when collapsed — see §10 fix) |
| `dashboard.rs:2223` (sidebar footer) | `gamma_color` | Sibling `"{n} monitor(s) · {footer_detail}"` text |
| `dashboard.rs:4777` (solar phase legend) | `accent` | Adjacent phase label text |
| `displays_tab.rs:4101` (monitor color mode) | `color_mode_accent` | Adjacent `color_mode.label()` text |
| `lib.rs:1451` (flyout status pill) | `dot_color` | Adjacent `pill_text` label; comment at `lib.rs:1293` records the rule |

`cap_badge` / `cap_badge_owned` (`lib.rs:2526-2544`) carry the signal in
their text; color only reinforces. `backend_badge_color`
(`displays_tab.rs:5138`) likewise only colors a text badge.

## §7 — Token contrast (WCAG)

Existing test `text_contrast_meets_wcag_aa_in_both_modes` (`theme.rs:659`)
asserts, in **both** modes: primary/secondary text ≥ 4.5:1 on canvas and
card; muted and all semantic accents (warm/cool/alert/green) ≥ 3.0:1 on
canvas. Independent recomputation of the palette values in
`palette_for` (theme.rs:240-303) agrees: worst cases are light-mode
`text_muted` 3.46:1 on canvas / 3.67:1 on card, dark-mode `text_muted`
4.07:1 — all at the ≥3.0 floor the test enforces for non-body text.
`hairline` borders sit at 1.23–1.28:1 by design (§9: "Low contrast by
default"; stronger `border_strong` reserved for focus/selection).

## §8 — Reduced motion (ADR-0008)

- `logic::effective_motion_duration` (`logic.rs:206`) collapses any
  duration to `Duration::ZERO` under reduced motion; tested by
  `reduced_motion_collapses_duration_to_instant`,
  `dashboard_tab_crossfade_is_120ms_and_collapses_under_reduced_motion`,
  `dashboard_window_fade_in_is_150ms_and_collapses_under_reduced_motion`.
- The flag is read from the Windows client-area animation setting once at
  startup (`app_state.rs:68`, `lib.rs:247-250`: `cx.set_reduce_motion`),
  and the only two `with_animation` sites (dashboard crossfade and
  window-open fade, `dashboard.rs:4570` and `:4609`) both route through
  the collapsing helpers. No other `with_animation` / `Animation::new`
  exists in `lumos-ui` or elsewhere in the workspace (grep-verified).
- Flyout stays instant per ADR-0008 (no animation sites in `lib.rs`
  flyout render).

## §9 — Focus visibility

- `Button::focus_ring_enabled` defaults to `true` in gpui-component
  0.11.0 (`button/button.rs:284`), and no `focus_ring(false)` call exists
  anywhere in the workspace (grep: 0 hits). The ring is drawn via
  `focus_style` with `theme.ring` seeded from the cool accent
  (`theme.rs:575`, ≥ 3.0:1 on canvas in both modes per §7 above).
- All interactive controls are `Button` / `Switch` / `Input` / `Slider`
  from gpui-component, which inherit the same focus handling.
- **Residual fix this ticket:** six icon-only buttons had only a
  hover tooltip as their name. They now also set
  `.accessibility_label(...)` (same text as the tooltip): header
  Open/Close Dashboard and Settings (`lib.rs`), Delete Profile and
  Remove Rule (`profiles_tab.rs`), Remove Rule and Add Rule
  (`settings.rs`). A grep for `Button::new` blocks with `.icon(` but no
  `.label(` and no `.tooltip(` now returns zero hits.
- **Blocked:** the keyboard-only walkthrough (Tab order, visible ring on
  every control in both themes) requires launching `--ui`; blocked by
  DXGI `0x887A002D` on this machine.

## §10 — Sidebar collapse / narrow viewport

The sidebar was previously fixed at 220px with no collapse path at all
(DESIGN.md §2 requires collapse into a drawer or compact rail). Fixed
this ticket:

- `LumosDashboardView.sidebar_collapsed` (transient view state) toggles
  the sidebar between 220px and a 64px icon rail; the toggle button
  (`dash-sidebar-collapse-toggle`) uses `PanelLeftClose` /
  `PanelLeftOpen` with `accessibility_label` + tooltip.
- In the rail, nav rows become icon-only with tooltip + accessible name
  (the tab label), group headings hide, and the footer reduces to the
  icon + status dots — the lone status dot and its text label hide
  together so the footer never becomes color-only.
- The window's `window_min_size` (720×480) plus the scrollable content
  column (`min_w_0`, `overflow_y_scrollbar`) keep the layout usable at
  the floor; the fixed 220px sidebar was 31% of that minimum width.
- **Blocked:** confirming the collapsed rail and narrow-viewport layout
  visually requires `--ui`; blocked by DXGI `0x887A002D`.

## No remaining default-template borders / card-over-everything

- Zero raw hex color literals outside `theme.rs` (grep
  `#[0-9A-Fa-f]{6}` in `crates/lumos-ui/src` excluding `theme.rs`: 0).
  The only `rgb()` outside `theme.rs` is `rgb_to_hsla`
  (`displays_tab.rs:5147`), which converts computed tint values, not a
  literal palette.
- All borders go through `theme::border_hairline()` /
  `theme::border_strong()` or a `*_border` from the tokenized variant
  helpers (`pill_button_variant`, `icon_surface_variant`); no
  hard-coded `border_color` with a literal color exists.
- Section groups are separated by whitespace (`gap` + section labels);
  cards are reserved for the header, profile editor, and per-monitor
  panels. No template-style boxed-everything layout remains.

## Blocked-by-environment items (not faked)

1. Manual light + dark walkthrough of all 11 §10 items — `--ui` does
   not launch (DXGI `0x887A002D`).
2. Keyboard-only walkthrough — same blocker.
3. Reduced-motion visual check under the Windows setting — same blocker
   (logic-level coverage above stands in).
4. Sidebar-collapse / narrow-viewport visual check — same blocker.

These should be re-run on a machine where `--ui` launches; the headless
evidence above is the substitute for now.
