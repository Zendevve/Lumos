# windows-crate notes (0.62)

Gotchas learned the hard way (Phase 3). Consult before calling a
windows-crate API that has no existing call site in `crates/`.

## Lookup order

1. Grep `crates/` for an existing call site — precedents: `power_events.rs`
   (class registration, `CreateWindowExW`, timers, `GetModuleHandleW`),
   `flyout.rs` (`SetWindowPos`/show), `ddcci.rs` (dxva2 physical-monitor
   handles), `host.rs` (pump-thread ownership).
2. Grep the registry source for the exact signature:
   `$env:USERPROFILE\.cargo\registry\src\*\windows-0.62.2\src\Windows\Win32\*\mod.rs`

## Names and modules that differ from intuition

- Capabilities string: **`CapabilitiesRequestAndCapabilitiesReply`**
  (dxva2), not `GetCapabilitiesString`. `GetCapabilitiesStringLength`
  exists. The reply buffer is ASCII bytes (`&mut [u8]`).
- MCCS capability-string range values are **hexadecimal**:
  `vcp(16(01 64))` means max `0x64` = 100.
- `COLORREF` lives in `Win32::Foundation`, not `Graphics::Gdi`.
- `GetClientRect` lives in `UI::WindowsAndMessaging` and returns
  `Result<()>` taking `*mut RECT`.
- `InvalidateRect` lives in `Graphics::Gdi`:
  `InvalidateRect(Some(hwnd), None, true)`.
- `WS_EX_TOPMOST` is a `WINDOW_EX_STYLE` const in `WindowsAndMessaging`
  (import it; it is not pulled in by `HWND_TOPMOST`).

## Signatures (0.62)

- `GetModuleHandleW(PCWSTR::null()) -> Result<HINSTANCE-via-.0>`:
  `HINSTANCE(hmodule.0)`, `.map_err(...)` on the `Result`.
- `CreateWindowExW(exstyle, class, title, style, x, y, w, h, None,
  Some(HMENU::default()), Some(hinstance), None) -> Result<HWND>`;
  check `hwnd.is_invalid() || hwnd.0.is_null()` after.
- `SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, flags) -> Result<()>`:
  discard with `let _ =`.
- `SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha: u8, LWA_ALPHA)`
  — flag is the `LAYERED_WINDOW_ATTRIBUTES_FLAGS` const, not a raw `u32`.
- `SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(ptr), Default::default())`
  — action is `SYSTEM_PARAMETERS_INFO_ACTION(48)` if the const is not
  imported.
- `CreateFontW` precision/charset/pitch params are wrapper structs
  (`FONT_CHARSET`, `FONT_OUTPUT_PRECISION`, `FONT_CLIP_PRECISION`,
  `FONT_QUALITY`) except pitch-and-family, which is a plain `u32`
  (`DEFAULT_PITCH.0 as u32`). Face-name strings: hold in a
  `OnceLock<Vec<u16>>`, never `.leak()` per call.
- `SelectObject`/`DeleteObject` take `HGDIOBJ`: wrap handle raw pointers
  (`HGDIOBJ(font.0)`). `prev.is_invalid()` guards re-selection.
- `CreateCompatibleBitmap(hdc, w, h)` takes `HDC` directly;
  `BitBlt`'s source DC is `Option<HDC>` (`Some(mem)`).
- `GetTextExtentPoint32W(dc, &[u16], *mut SIZE) -> BOOL` and
  `TextOutW(dc, x, y, &[u16]) -> BOOL` — no length argument; slice the
  visible units yourself.

## Ownership rules

- Windows created for toasts/HUDs live and die on the message-pump
  thread that created them (`host.rs` pump owns `OsdToast`); create
  lazily on first use there, destroy by dropping the owner on that
  thread before the pump exits.
- Pair every GDI create with its delete in the same function
  (DC/bitmap/brush/pen/font) — paint code included. See Rule 3.
