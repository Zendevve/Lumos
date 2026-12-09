# GPUI crate notes (gpui-kit 0.11.0)

Gotchas learned the hard way (Phase 4). Consult before writing GPUI
view code with no existing call site in `crates/lumos-ui/src`.

## Lookup order

1. Grep `crates/lumos-ui/src` for an existing call site of the same
   component/API.
2. Grep the registry source — component code does **not** live in the
   `gpui-kit` package (it re-exports):
   - Components: `$env:USERPROFILE\.cargo\registry\src\*\gpui-component-0.11.0\src\`
     (`button\button.rs`, `slider.rs`, `switch.rs`, `tooltip.rs`, …)
   - Animation/App: `gpui-pre-0.3.14\src\…` (`animation.rs`, easing
     factories such as `ease_out_quint()`)
   - Tooltip defaults: `gpui-base-0.11.0` (`TooltipDefaults`)

## API facts (verified against pinned sources, Phase 4)

- **Animation:** `with_animation(id, Animation::new(dur).with_easing(ease_out_quint()), |el, delta| el.opacity(delta))`.
  A tuple id re-runs the animation from `delta = 0` when any key
  component changes; animations also run on first mount.
  `(&str, &str)` is not an `ElementId`; a single `&str` works
  (e.g. `tab.id()`).
- **Reduced Motion:** `App::set_reduce_motion(bool)` at startup makes
  one-shot `with_animation` render at the end state (delta = 1)
  immediately. Lumos pairs it with the pure `effective_motion_duration`
  seam in `lumos-ui` logic.
- **Button press feedback is color-only:** `button.rs` exposes
  `.hover(color)` / `.active(color)` background fields — no press
  scale, no transform-origin API, no CSS transforms in GPUI. Use
  shade steps (theme triples, see `CODING_STANDARDS.md`).
- **Tooltips:** Button has `.tooltip()`, `.tooltip_with_action()`,
  `.tooltip_placement(Placement)`, `.tooltip_show_delay(Duration)`;
  Switch has only `.tooltip()` / `.tooltip_show_delay()`. Library
  defaults: 500 ms show delay, 300 ms grace, 150 ms enter, 200 ms
  slide (`gpui-base` `TooltipDefaults`; `gpui-component` `tooltip.rs`).
- **Free upstream craft — do not reimplement:** slider thumb spring
  hover ring (stays up while dragging/focused), switch spring thumb
  (reverses mid-flight on interruption), button focus ring
  (`focus_ring_enabled` defaults true).
