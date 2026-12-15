# CODING_STANDARDS.md — judgement calls for review

Read during code review, not implementation. Mechanical rules live in
tooling (fmt/clippy/tests); this file holds only the calls a reviewer
must judge. Architecture rules stay in `AGENTS.md`; decisions and their
trade-offs stay in `docs/adr/`.

## UI theme tokens

- Button variant helpers consume the shade triples in `theme.rs`
  (`resting_shade_triple`, `selected_shade_triple`,
  `accent_warm_shade_triple`). A hover/active pair encoded at a call
  site is a finding: extend a triple and cover it with the ordering
  tests instead.
- Any prose claim about token ordering (audit, spec, ADR) names the
  tokens and is checked against the ladder/seam tests — on the dark
  palette the active shade is one step lighter than hover (press
  brightens). Lightness direction stated from memory was wrong in
  three Phase 4 documents before review caught it.

## Competitor-derived work

- Review against ADR-0009: MIT sources consultable (reimplementation default, reuse needs attribution), GPL/proprietary sources behaviour-only via the research inventories, Dimmer most-restrictive. PRs implementing clean-room-class features carry a source-basis attestation; verify it before approving.

## Motion

- New animation is reviewed against ADR-0008 (frequency decides;
  Flyout instant, Dashboard/OSD opacity-only, Reduced Motion collapses
  durations to zero). The ADR is the single source; do not restate or
  reinterpret it in code comments or specs.

## Documentation accuracy at phase close

- Roadmap deliverable nouns match shipped artifacts, and deferred
  halves are named in the same row. Precedents: "message-only HWND"
  shipped as a hidden tool window; "installer packaging" shipped as
  unsigned zip + prepared manifests, signing deferred (#17).
- Perf claims in `docs/PRD.md` point at measured values
  (`docs/perf-budgets.md`) or say unmeasured.

## Static state handoffs

- A static slot (`OnceLock`, `LazyLock`, registry) read via `.get()`
  traces to an init site (`set`/`get_or_init`) reachable before the
  first read on every path that arms it. An uninitialized slot reads
  as the empty state forever: the #83 hook proc saw "disarmed"
  permanently while pure-decision tests stayed green. The CI grep
  guard covers same-file init presence; reachability-before-first-read
  stays a review call.
- Publish/init/clear seams carry a roundtrip test (publish, visible
  via the consumer accessor, clear, gone). Pure decision tests beside
  an adapter do not cover the wiring between the two.
