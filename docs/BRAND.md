# Lumos Brand Guide

The Lumos identity is the geometric mark and the lowercase `lumos` wordmark
(mark, vertical separator, wordmark). The logo is monochrome by design: it
takes the foreground color of whatever surface it sits on. No accent colors,
gradients, glows, or shadows are part of the mark.

Canonical sources are the SVG masters in `assets/branding/`; generated
binaries are committed alongside them and rebuilt by one deterministic script
(no rasterizer tooling is needed for normal Cargo builds).

## Asset inventory

| Asset | Path | Use |
|---|---|---|
| Mark | `assets/branding/lumos-mark.svg` | Mark only (icon badges, tray, favicons) |
| Lockup (canonical) | `assets/branding/lumos-lockup.svg` | Mark + separator + wordmark, black on transparent |
| Lockup (light) | `assets/branding/lumos-lockup-light.svg` | Dark glyphs (`#1C1A17`) for light surfaces |
| Lockup (dark) | `assets/branding/lumos-lockup-dark.svg` | Light glyphs (`#F4F4F6`) for dark surfaces |
| App icon | `assets/branding/app-icon.ico` | Executable icon (16/20/24/32/40/48/64/128/256) |
| App icon preview | `assets/branding/app-icon-256.png` | 256px render of the app icon |
| Tray mark (light taskbar) | `assets/branding/tray-mark-light-taskbar.{png,rgba}` | Dark mark for a light Windows taskbar |
| Tray mark (dark taskbar) | `assets/branding/tray-mark-dark-taskbar.{png,rgba}` | Light mark for a dark Windows taskbar |
| Review sheet | `assets/branding/preview/contact-sheet.png` | Variants on both themes at several sizes |

## Variants and color rules

- **App icon.** Near-black `#0B0B0D` rounded-square tile, corner radius
  ~22% of the tile, white mark centered at ~62% of the tile height. The
  tile is dark on purpose: it reads on both light and dark Explorer and
  taskbar backgrounds. Do not recolor the tile or add a border.
- **In-app lockup and mark.** Rendered as alpha-mask SVG tinted with the
  theme's primary foreground (`#1C1A17` light, `#F4F4F6` dark). Never
  hardcode a fill color in UI code; let the theme token carry it.
- **Tray.** The mark only, in the variant matching the taskbar theme
  (`SystemUsesLightTheme`): dark mark on a light taskbar, light mark on
  a dark taskbar. Paused and offline states keep the same mark; status
  lives in the tooltip and menu.
- **Naming.** The wordmark is a graphic — lowercase `lumos`. Prose,
  metadata, tooltips, window titles, and accessible labels always use
  `Lumos`. The product name, package identifier `Lumos.Lumos`, and
  publisher `Lumos Contributors` do not change.

## Clearspace and minimum size

- Keep a clearspace of at least the height of the separator (the gap
  between mark and wordmark) around the lockup on all sides; keep one
  quarter of the mark height around the standalone mark.
- Lockup minimum: 96px wide (wordmark legible). Mark minimum: 16px
  (tray size); use the app icon tile below that.
- Never stretch, rotate, outline, emboss, or re-typeset the wordmark.
  Use the canonical SVGs; do not redraw the `lumos` letters.

## Regenerating assets

```powershell
node scripts/generate-brand-assets.mjs          # rebuild generated files
node scripts/generate-brand-assets.mjs --check  # verify committed files are current
```

The script reads `lumos-mark.svg` and `lumos-lockup.svg` and rewrites the
generated variants, `.ico`, tray RGBA/PNG sources, and the contact sheet.
Edit the canonical SVGs first, regenerate, and commit the outputs together.

## Do / Don't

| Do | Don't |
|---|---|
| Use the theme lockup variant for the surface | Put the dark variant on a light background (or vice versa) |
| Keep the app icon tile `#0B0B0D` with the white mark | Add accent colors, gradients, glows, or borders to the logo |
| Regenerate from the canonical SVGs | Hand-edit generated `.ico`/PNG/RGBA files |
| Keep status in text (tooltip, menu, status dot + label) | Encode status in the logo itself |
| Use `lumos` only inside the graphic wordmark | Write the lowercase form in prose or metadata |
