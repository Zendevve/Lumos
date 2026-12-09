# Competitor license classes govern parity adoption: MIT consultable, GPL/proprietary clean-room, Dimmer most-restrictive

Parity work (see the wayfinder map) draws features from six competitors under incompatible terms — MIT (LightBulb, Monitorian repo code, Twinkle Tray), GPL-3.0 (ScreenTemperature), proprietary EULA (f.lux), and self-conflicting texts (Dimmer) — while Lumos ships under a proprietary personal-use license. Adoption therefore follows license class, not feature desirability: MIT sources may be consulted and reused with attribution retained, defaulting to Rust-idiom reimplementation; GPL and proprietary sources are behaviour-only (the research inventories are the implementation spec, source never consulted by implementers); Dimmer is treated as proprietary-equivalent under its most restrictive text until the owner clarifies. Monitorian's Store add-on code, absent from the repo, sits in the proprietary tier. Any exception reopens via a new grilling ticket on the map, never an ad-hoc PR call.

## Considered Options

- **Treat all open-source competitors alike:** rejected — GPL-3.0 code reuse would force copyleft terms onto proprietary Lumos; the MIT/GPL distinction is load-bearing.
- **Seek Dimmer owner clarification up front:** rejected for now — dormant since 2022 and the restrictive default costs nothing; revisit only if a disposition marks a Dimmer feature adopt-critical.
- **Preemptive attribution packaging:** rejected — `THIRD_PARTY_NOTICES` ships only when MIT reuse actually happens; notices for code never taken would be cargo-cult compliance.

## Consequences

- Implementation tickets for clean-room-class features quote the behaviour section of `docs/research/<app>.md` (on `research/<app>` branches) as their spec; gaps go back to the map, not to competitor docs or memory.
- PRs implementing clean-room-class features carry a source-basis attestation; reviewers check it via the "Competitor-derived work" section of `CODING_STANDARDS.md`.
- Competitor names appear only nominatively (research/disposition docs); no help text, assets, or branding are copied from proprietary sources.
