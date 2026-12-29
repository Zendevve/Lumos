//! In-app Lumos brand assets: the mark and horizontal lockup, rendered
//! as monochrome SVGs tinted through the active theme's primary
//! foreground token. Canonical masters live in `assets/branding`;
//! the byte copies below are embedded at compile time so no runtime
//! asset files are needed.

use gpui_kit::component::Icon;
use gpui_kit::gpui::{Styled, px};

use crate::theme;

pub const MARK_SVG: &[u8] = include_bytes!("../../../assets/branding/lumos-mark.svg");
pub const LOCKUP_SVG: &[u8] = include_bytes!("../../../assets/branding/lumos-lockup.svg");

/// Horizontal lockup (mark | separator | `lumos`) at the given height,
/// tinted with [`theme::text_primary`].
pub fn lockup_icon(height_px: f32) -> Icon {
    Icon::default()
        .data(LOCKUP_SVG)
        .size(px(height_px))
        .text_color(theme::text_primary())
}

/// Mark only, at the given height, tinted with [`theme::text_primary`].
pub fn mark_icon(height_px: f32) -> Icon {
    Icon::default()
        .data(MARK_SVG)
        .size(px(height_px))
        .text_color(theme::text_primary())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_brand_svgs_are_valid_documents() {
        for (name, svg) in [("mark", MARK_SVG), ("lockup", LOCKUP_SVG)] {
            let text = std::str::from_utf8(svg).expect("brand SVG is UTF-8");
            assert!(text.contains("<svg"), "{name} missing <svg root");
            assert!(text.contains("</svg>"), "{name} missing </svg>");
            assert!(text.contains("viewBox"), "{name} missing viewBox");
        }
        // Lockup must carry the traced wordmark geometry, not a placeholder.
        let lockup = std::str::from_utf8(LOCKUP_SVG).unwrap();
        assert!(
            lockup.contains("M852 96"),
            "lockup should contain the traced wordmark"
        );
        let mark = std::str::from_utf8(MARK_SVG).unwrap();
        assert!(
            mark.contains("M426 0"),
            "mark should be the 6-point polygon"
        );
    }
}
