# Gate hardware brightness writes behind EEPROM protection

While software color temperature and gamma dimming interpolate smoothly at 30 Hz via Gamma Ramps, hardware brightness writes (`dxva2` DDC/CI and laptop WMI) are strictly decoupled: interactive slider drags debounce (`>= 250 ms`) or require explicit release commit (`commit_hardware: true`), and scheduled hardware updates require both a `>= 2%` delta and a `>= 60 s` cooldown.

## Consequences

- Monitor NVRAM/EEPROM is protected from premature wear caused by high-frequency VCP `0x10` writes during solar transitions or slider drags.
- Software color transitions complete in ~1.2 s smoothly while panel backlight steps discretely only when the EEPROM guard permits.
