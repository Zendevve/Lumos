# Phase 4: UI motion policy — Flyout stays instant, Dashboard and OSD Toast are opacity-only, Reduced Motion follows the Windows setting

Phase 4 (v0.4.0, UI/UX Polish) is bounded to the seven findings of the 2026-12-08 Emil-lens audit of `lumos-ui`/`lumos-win32` OSD — no layout, spacing, typography, or visual-redesign work. Motion follows frequency: the Flyout is a 100+/day surface and never animates (instant show/hide, instant hover snap, permanently); the Dashboard is occasional, so tab switches crossfade opacity-only (~120 ms ease-out) and window open fades in (~150 ms), with no translate or scale anywhere; the OSD Toast gains a ~120 ms fade-in over its existing 1600 ms hold and ~150 ms fade-out. Press feedback is a shade step (hover one shade lighter than active, everywhere), because gpui-component's Button exposes hover/active colors only — no press-scale or transform-origin API exists upstream and GPUI divs have no CSS transforms. Reduced Motion is read from the Windows client-area animation setting (`SPI_GETCLIENTAREAANIMATION`) at UI startup and threaded through the theme; there is deliberately no Lumos config toggle in Phase 4. Tooltips are added to icon-only controls only, using gpui-component's built-in delayed-show/slide behavior.

## Considered Options

- **Wrap/fork gpui-component for true transform feedback (scale-on-press, origin-aware popover growth):** rejected for v0.4.0. Forking pinned `_components` (AGENTS.md Rule 5 pins gpui-kit precisely to avoid drift) is a maintenance tax that outlives the phase; shade-step press feedback plus opacity fades capture most of the felt difference. Revisit only with a dedicated spec.
- **Micro-fades on the Flyout (show/hide, hover):** rejected permanently. At keyboard-command frequency any animation reads as delay (the Raycast rule); instant is the design, not a missing feature. Recorded here so nobody "polishes" it later without reopening this decision.
- **Lumos `general.reduce_motion` config toggle (in addition to or instead of the Windows setting):** deferred. The Windows setting is the user's already-expressed preference; a second source of truth needs a user asking for override control first.
- **Open-ended UI/UX pass beyond the audit rows:** rejected. Phase 4 scope is the audit list; new findings go through triage as their own issues.

## Consequences

- Verification is logic-level (reduced-motion flag threading, hover/active shade ordering) plus a manual slow-motion review checklist in the Phase 4 spec; no new perf harness — motion is opacity-only and daemon budgets are untouched by construction.
- Any future motion added to the Flyout, Dashboard, or OSD Toast must clear this policy: frequency first, opacity-only, Reduced Motion collapses durations to zero.
