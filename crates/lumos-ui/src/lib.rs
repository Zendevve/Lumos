//! On-demand GPUI interface (`--ui`) for Lumos using pinned `gpui-kit = "=0.11.0"`.
//!
//! Strictly isolated from `--daemon` so closing the flyout tears down the
//! DirectX/GPU context and returns idle VRAM usage to 0 MB.

use gpui_kit::*;

use gpui_kit::component::button::*;
use gpui_kit::component::label::Label;

use gpui_kit::component::{Theme, ThemeMode, h_flex, v_flex};
use lumos_core::color::{NEUTRAL_KELVIN, kelvin_to_rgb};

/// Minimalist dark-first flyout hello-world view matching Lumos visual tokens.
pub struct LumosFlyoutApp {
    preview_kelvin: u32,
}

impl LumosFlyoutApp {
    pub fn new() -> Self {
        Self {
            preview_kelvin: 3400,
        }
    }
}

impl Default for LumosFlyoutApp {
    fn default() -> Self {
        Self::new()
    }
}

impl Render for LumosFlyoutApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rgb_mul = kelvin_to_rgb(f64::from(self.preview_kelvin));

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .bg(rgb(0x0B0B0D))
            .border_1()
            .border_color(rgb(0x24242B))
            .text_color(rgb(0xF4F4F6))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(Label::new("Lumos").text_color(rgb(0xF4F4F6)))
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .bg(rgb(0x141418))
                            .border_1()
                            .border_color(rgb(0x24242B))
                            .text_size(px(12.))
                            .text_color(rgb(0xF5A623))
                            .child(format!("{}K • Ready", self.preview_kelvin)),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(px(8.))
                    .bg(rgb(0x141418))
                    .border_1()
                    .border_color(rgb(0x24242B))
                    .child(Label::new("GPUI Flyout Surface (Phase 0)"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(0x9A9AA6))
                            .child(format!(
                                "CIE Planckian RGB @ {}K: [{:.2}, {:.2}, {:.2}]",
                                self.preview_kelvin, rgb_mul[0], rgb_mul[1], rgb_mul[2]
                            )),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .mt_auto()
                    .justify_between()
                    .child(
                        Button::new("toggle-temp")
                            .outline()
                            .label("Toggle 3400K / 6500K")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.preview_kelvin = if this.preview_kelvin == 3400 {
                                    NEUTRAL_KELVIN as u32
                                } else {
                                    3400
                                };
                                cx.notify();
                            })),
                    )
                    .child(Button::new("dismiss").primary().label("Dismiss").on_click(
                        |_, window, cx| {
                            window.remove_window();
                            cx.quit();
                        },
                    )),
            )
    }
}

/// Launches the frameless dark GPUI flyout window (Phase 0 hello-world proof of life).
pub fn run_ui() {
    tracing::info!("Launching Lumos GPUI flyout window");

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(360.), px(440.)), cx)),
                titlebar: None,
                is_resizable: false,
                kind: WindowKind::PopUp,
                ..Default::default()
            };

            gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| LumosFlyoutApp::new()))
                .expect("failed to open Lumos GPUI flyout window");
        });
}
