//! Compact scrollable Settings Drawer view rendered inside the `360x440` Lumos flyout.

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable, Size, StyledExt as _};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, Context, Entity, Hsla, IntoElement, ParentElement, SharedString, Styled, Window, div, px,
};
use lumos_core::config::{AppRuleAction, LumosConfig, ScheduleMode};
use lumos_display::registry::GammaRangeStatus;

use crate::logic::format_rule_action_label;
use crate::theme;

/// Settings data snapshot borrowed by [`render_settings_drawer`].
pub(crate) struct SettingsViewProps<'a> {
    pub config: Option<&'a LumosConfig>,
    pub running_apps: &'a [String],
    pub pending_rule_action: AppRuleAction,
    pub gamma_status: GammaRangeStatus,
    pub gamma_status_unlocked_by_daemon: bool,
    pub uac_in_progress: bool,
    pub gamma_notice: Option<&'a str>,
    pub settings_feedback: Option<&'a (String, bool)>,
    pub lat_input: &'a Entity<InputState>,
    pub lon_input: &'a Entity<InputState>,
    pub sunrise_input: &'a Entity<InputState>,
    pub sunset_input: &'a Entity<InputState>,
    pub app_rule_input: &'a Entity<InputState>,
}

fn chip_variant(selected: bool, cx: &App) -> (ButtonCustomVariant, Hsla) {
    if selected {
        // Sidebar pattern (#20, via `selected_shade_triple`); the accent
        // border carries selected-vs-hovered.
        let (rest, hover, active) = theme::selected_shade_triple();
        let style = ButtonCustomVariant::new(cx)
            .color(rest)
            .foreground(theme::text_primary())
            .hover(hover)
            .active(active);
        (style, theme::accent_cool())
    } else {
        let (rest, hover, active) = theme::resting_shade_triple();
        let style = ButtonCustomVariant::new(cx)
            .color(rest)
            .foreground(theme::text_secondary())
            .hover(hover)
            .active(active);
        (style, theme::border_hairline())
    }
}

fn subtle_btn_variant(cx: &App) -> (ButtonCustomVariant, Hsla) {
    let (rest, hover, active) = theme::resting_shade_triple();
    let style = ButtonCustomVariant::new(cx)
        .color(rest)
        .foreground(theme::text_primary())
        .hover(hover)
        .active(active);
    (style, theme::border_strong())
}

pub(crate) fn render_settings_drawer<V: 'static>(
    props: SettingsViewProps<'_>,
    _window: &mut Window,
    cx: &mut Context<V>,
    callbacks: SettingsCallbacks<V>,
) -> impl IntoElement {
    let config = props.config;
    let schedule_mode = config.map_or(ScheduleMode::Solar, |c| c.schedule.mode);
    let pause_fullscreen = config.is_some_and(|c| c.automation.pause_on_fullscreen);
    let autostart = config.is_some_and(|c| c.general.autostart);
    let rules = config.map(|c| c.app_rules.as_slice()).unwrap_or(&[]);

    let on_mode = callbacks.on_schedule_mode;
    let on_apply_solar = callbacks.on_apply_solar;
    let on_apply_manual = callbacks.on_apply_manual;
    let on_toggle_fullscreen = callbacks.on_toggle_fullscreen;
    let on_toggle_autostart = callbacks.on_toggle_autostart;
    let on_set_rule_action = callbacks.on_set_rule_action;
    let on_add_rule_input = callbacks.on_add_rule_input;
    let on_add_running_app = callbacks.on_add_running_app;
    let on_refresh_apps = callbacks.on_refresh_apps;
    let on_toggle_existing_rule = callbacks.on_toggle_existing_rule;
    let on_remove_rule = callbacks.on_remove_rule;
    let on_unlock_gamma = callbacks.on_unlock_gamma;

    let unlocked = props.gamma_status.is_unlocked() || props.gamma_status_unlocked_by_daemon;

    let (solar_style, solar_border) = chip_variant(schedule_mode == ScheduleMode::Solar, cx);
    let (manual_style, manual_border) = chip_variant(schedule_mode == ScheduleMode::Manual, cx);
    let (static_style, static_border) = chip_variant(schedule_mode == ScheduleMode::Static, cx);
    let (apply_solar_style, apply_solar_border) = subtle_btn_variant(cx);
    let (apply_manual_style, apply_manual_border) = subtle_btn_variant(cx);
    let (action_style, action_border) = subtle_btn_variant(cx);
    let (add_rule_style, add_rule_border) = subtle_btn_variant(cx);
    let (unlock_style, unlock_border) = if unlocked {
        chip_variant(false, cx)
    } else {
        let (rest, hover, active) = theme::accent_warm_shade_triple();
        (
            ButtonCustomVariant::new(cx)
                .color(rest)
                .foreground(theme::bg_canvas())
                .hover(hover)
                .active(active),
            theme::accent_warm(),
        )
    };

    let running_chips: Vec<(usize, String)> = props
        .running_apps
        .iter()
        .filter(|app| {
            !rules
                .iter()
                .any(|r| r.process_name.eq_ignore_ascii_case(app))
        })
        .take(5)
        .cloned()
        .enumerate()
        .collect();

    let running_chip_buttons: Vec<_> = running_chips
        .into_iter()
        .map(|(idx, exe)| {
            let (chip_v, chip_b) = chip_variant(false, cx);
            let label = format!("+ {exe}");
            Button::new(("pick-app", idx))
                .compact()
                .small()
                .custom(chip_v)
                .border_1()
                .border_color(chip_b)
                .label(SharedString::from(label))
                .disabled(config.is_none())
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    on_add_running_app(this, exe.clone(), window, cx);
                }))
        })
        .collect();

    let rule_rows: Vec<_> = rules
        .iter()
        .enumerate()
        .map(|(idx, rule)| {
            let exe_for_toggle = rule.process_name.clone();
            let exe_for_delete = rule.process_name.clone();
            let action_label = format_rule_action_label(rule);
            let (toggle_v, toggle_b) = chip_variant(false, cx);
            div()
                .px(theme::space_8())
                .py(theme::space_4())
                .rounded(theme::radius_small())
                .bg(theme::bg_elevated())
                .border_1()
                .border_color(theme::border_hairline())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme::type_metadata())
                        .text_color(theme::text_primary())
                        .child(SharedString::from(rule.process_name.clone())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            Button::new(("rule-toggle", idx))
                                .compact()
                                .small()
                                .when(rule.action == AppRuleAction::Pause, |this| {
                                    this.child(
                                        Icon::new(IconName::Check)
                                            .size(px(12.0))
                                            .text_color(theme::text_primary()),
                                    )
                                })
                                .custom(toggle_v)
                                .border_1()
                                .border_color(toggle_b)
                                .label(action_label)
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_toggle_existing_rule(
                                        this,
                                        exe_for_toggle.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("rule-del", idx))
                                .compact()
                                .small()
                                .ghost()
                                .icon(IconName::Delete)
                                .accessibility_label("Remove Rule")
                                .tooltip("Remove Rule")
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_remove_rule(this, exe_for_delete.clone(), window, cx);
                                })),
                        ),
                )
        })
        .collect();

    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scrollbar()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(theme::space_24())
                .pr(theme::space_4())
                .pb(theme::space_4())
                // Feedback banner (validation error or saved confirmation)
                .when_some(props.settings_feedback, |this, (msg, is_err)| {
                    let is_err = *is_err;
                    let (fill, border) = if is_err {
                        theme::warning_surface()
                    } else {
                        (
                            theme::bg_elevated(),
                            theme::status_green(),
                        )
                    };
                    let text_color = if is_err {
                        theme::text_primary()
                    } else {
                        theme::status_green()
                    };
                    this.child(
                        div()
                            .px(theme::space_12())
                            .py(theme::space_8())
                            .rounded(theme::radius_control())
                            .bg(fill)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .gap(theme::space_8())
                            .child(
                                Icon::new(if is_err {
                                    IconName::TriangleAlert
                                } else {
                                    IconName::Check
                                })
                                .size(px(12.0))
                                .text_color(border),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(theme::type_metadata())
                                    .text_color(text_color)
                                    .child(SharedString::from(msg.clone())),
                            ),
                    )
                })
                // 1. Schedule Mode & Coordinates / Times card
                .child(
                    div()
                        .p(theme::space_16())
                        .rounded(theme::radius_card())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .flex_col()
                        .gap(theme::space_12())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(theme::type_section_label())
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Circadian Schedule"),
                                )
                                .when_some(config, |this, cfg| {
                                    this.child(
                                        div()
                                            .text_size(theme::type_metadata())
                                            .text_color(theme::text_muted())
                                            .child(format!(
                                                "{}K -> {}K",
                                                cfg.schedule.day_kelvin, cfg.schedule.night_kelvin
                                            )),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(6.0))
                                .child(
                                    Button::new("sched-solar")
                                        .flex_1()
                                        .compact()
                                        .small()
                                        .when(schedule_mode == ScheduleMode::Solar, |this| {
                                            this.child(
                                                Icon::new(IconName::Check)
                                                    .size(px(12.0))
                                                    .text_color(theme::text_primary()),
                                            )
                                        })
                                        .custom(solar_style)
                                        .border_1()
                                        .border_color(solar_border)
                                        .label("Solar")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_mode(this, ScheduleMode::Solar, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("sched-manual")
                                        .flex_1()
                                        .compact()
                                        .small()
                                        .when(schedule_mode == ScheduleMode::Manual, |this| {
                                            this.child(
                                                Icon::new(IconName::Check)
                                                    .size(px(12.0))
                                                    .text_color(theme::text_primary()),
                                            )
                                        })
                                        .custom(manual_style)
                                        .border_1()
                                        .border_color(manual_border)
                                        .label("Manual")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_mode(this, ScheduleMode::Manual, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("sched-static")
                                        .flex_1()
                                        .compact()
                                        .small()
                                        .when(schedule_mode == ScheduleMode::Static, |this| {
                                            this.child(
                                                Icon::new(IconName::Check)
                                                    .size(px(12.0))
                                                    .text_color(theme::text_primary()),
                                            )
                                        })
                                        .custom(static_style)
                                        .border_1()
                                        .border_color(static_border)
                                        .label("Static")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_mode(this, ScheduleMode::Static, window, cx);
                                        })),
                                ),
                        )
                        .when(schedule_mode == ScheduleMode::Solar, |this| {
                            this.child(
                                div()
                                    .p(theme::space_8())
                                    .rounded(theme::radius_small())
                                    .bg(theme::bg_elevated())
                                    .flex()
                                    .items_end()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(theme::space_4())
                                            .child(
                                                div()
                                                    .text_size(theme::type_metadata())
                                                    .text_color(theme::text_muted())
                                                    .child("Latitude"),
                                            )
                                            .child(Input::new(props.lat_input).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(theme::space_4())
                                            .child(
                                                div()
                                                    .text_size(theme::type_metadata())
                                                    .text_color(theme::text_muted())
                                                    .child("Longitude"),
                                            )
                                            .child(Input::new(props.lon_input).xsmall()),
                                    )
                                    .child(
                                        Button::new("apply-solar")
                                            .compact()
                                            .small()
                                            .custom(apply_solar_style)
                                            .border_1()
                                            .border_color(apply_solar_border)
                                            .label("Apply")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(
                                                move |this, _ev, window, cx| {
                                                    on_apply_solar(this, window, cx);
                                                },
                                            )),
                                    ),
                            )
                        })
                        .when(
                            schedule_mode == ScheduleMode::Solar
                                && config.is_some_and(|c| {
                                    c.schedule.latitude.is_none() || c.schedule.longitude.is_none()
                                }),
                            |this| {
                                this.child(
                                    div()
                                        .text_size(theme::type_metadata())
                                        .text_color(theme::text_muted())
                                        .child("No coordinates set — using fallback 06:30 / 18:00 until applied."),
                                )
                            },
                        )
                        .when(schedule_mode == ScheduleMode::Manual, |this| {
                            this.child(
                                div()
                                    .p(theme::space_8())
                                    .rounded(theme::radius_small())
                                    .bg(theme::bg_elevated())
                                    .flex()
                                    .items_end()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(theme::space_4())
                                            .child(
                                                div()
                                                    .text_size(theme::type_metadata())
                                                    .text_color(theme::text_muted())
                                                    .child("Sunrise (HH:MM)"),
                                            )
                                            .child(Input::new(props.sunrise_input).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(theme::space_4())
                                            .child(
                                                div()
                                                    .text_size(theme::type_metadata())
                                                    .text_color(theme::text_muted())
                                                    .child("Sunset (HH:MM)"),
                                            )
                                            .child(Input::new(props.sunset_input).xsmall()),
                                    )
                                    .child(
                                        Button::new("apply-manual")
                                            .compact()
                                            .small()
                                            .custom(apply_manual_style)
                                            .border_1()
                                            .border_color(apply_manual_border)
                                            .label("Apply")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(
                                                move |this, _ev, window, cx| {
                                                    on_apply_manual(this, window, cx);
                                                },
                                            )),
                                    ),
                            )
                        })
                        .when(schedule_mode == ScheduleMode::Static, |this| {
                            this.child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_secondary())
                                    .child("Static mode holds your chosen Kelvin & brightness without solar transitions."),
                            )
                        }),
                )
                // 2. App Whitelist & Rules Picker
                .child(
                    div()
                        .p(theme::space_16())
                        .rounded(theme::radius_card())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .flex_col()
                        .gap(theme::space_12())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(theme::type_section_label())
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("App Whitelist & Rules"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_size(theme::type_metadata())
                                                .text_color(theme::text_secondary())
                                                .child("Pause Fullscreen"),
                                        )
                                        .child(
                                            Switch::new("toggle-fullscreen")
                                                .checked(pause_fullscreen)
                                                .disabled(config.is_none())
                                                .with_size(Size::Small)
                                                .color(theme::accent_cool())
                                                .on_change(cx.listener(
                                                    move |this, checked: &bool, window, cx| {
                                                        on_toggle_fullscreen(
                                                            this, *checked, window, cx,
                                                        );
                                                    },
                                                )),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            Input::new(props.app_rule_input)
                                                .xsmall()
                                                .cleanable(true),
                                        ),
                                )
                                .child(
                                    Button::new("rule-action-toggle")
                                        .compact()
                                        .small()
                                        .when(
                                            props.pending_rule_action == AppRuleAction::Pause,
                                            |this| {
                                                this.child(
                                                    Icon::new(IconName::Check)
                                                        .size(px(12.0))
                                                        .text_color(theme::text_primary()),
                                                )
                                            },
                                        )
                                        .custom(action_style)
                                        .border_1()
                                        .border_color(action_border)
                                        .label(match props.pending_rule_action {
                                            AppRuleAction::Pause => "Pause",
                                            AppRuleAction::Profile => "Neutral",
                                        })
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            let next = match props.pending_rule_action {
                                                AppRuleAction::Pause => AppRuleAction::Profile,
                                                AppRuleAction::Profile => AppRuleAction::Pause,
                                            };
                                            on_set_rule_action(this, next, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("add-app-rule")
                                        .compact()
                                        .small()
                                        .custom(add_rule_style)
                                        .border_1()
                                        .border_color(add_rule_border)
                                    .icon(IconName::Plus)
                                    .accessibility_label("Add Rule")
                                    .tooltip("Add Rule")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_add_rule_input(this, window, cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_4())
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(theme::type_metadata())
                                                .text_color(theme::text_muted())
                                                .child("Running apps quick-add:"),
                                        )
                                        .child(
                                            Button::new("refresh-running-apps")
                                                .compact()
                                                .small()
                                                .ghost()
                                                .label("Scan")
                                                .on_click(cx.listener(
                                                    move |this, _ev, window, cx| {
                                                        on_refresh_apps(this, window, cx);
                                                    },
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(4.0))
                                        .when(running_chip_buttons.is_empty(), |this| {
                                            this.child(
                                                div()
                                                    .text_size(theme::type_metadata())
                                                    .text_color(theme::text_muted())
                                                    .child("No unruled desktop windows detected"),
                                            )
                                        })
                                        .children(running_chip_buttons),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_4())
                                .when(rule_rows.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .text_size(theme::type_metadata())
                                            .text_color(theme::text_muted())
                                            .child("No app exceptions configured yet."),
                                    )
                                })
                                .children(rule_rows),
                        ),
                )
                // 3. System, Autostart & Registry Gamma Unlock card
                .child(
                    div()
                        .p(theme::space_16())
                        .rounded(theme::radius_card())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .flex_col()
                        .gap(theme::space_12())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_size(theme::type_section_label())
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .child("Start with Windows"),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme::type_metadata())
                                                .text_color(theme::text_muted())
                                                .child("Launches lumos.exe --daemon at sign-in"),
                                        ),
                                )
                                .child(
                                    Switch::new("toggle-autostart")
                                        .checked(autostart)
                                        .disabled(config.is_none())
                                        .with_size(Size::Small)
                                        .color(theme::accent_cool())
                                        .on_change(cx.listener(
                                            move |this, checked: &bool, window, cx| {
                                                on_toggle_autostart(this, *checked, window, cx);
                                            },
                                        )),
                                ),
                        )
                        .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme::space_8())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(theme::space_4())
                                        .child(
                                            div()
                                                .text_size(theme::type_section_label())
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .child("Extended Gamma Range"),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme::type_metadata())
                                                .text_color(if unlocked {
                                                    theme::status_green()
                                                } else {
                                                    theme::accent_warm()
                                                })
                                                .child(match props.gamma_status {
                                                    GammaRangeStatus::Unlocked => {
                                                        "Unlocked (GdiIcmGammaRange=256)".to_owned()
                                                    }
                                                    _ if unlocked => {
                                                        "Unlocked (daemon active)".to_owned()
                                                    }
                                                    GammaRangeStatus::Locked {
                                                        current_value: Some(v),
                                                    } => format!("Locked (value={v}; < 2700K clamped)"),
                                                    GammaRangeStatus::Locked {
                                                        current_value: None,
                                                    } => "Locked (Windows limits < 2700K ramps)"
                                                        .to_owned(),
                                                }),
                                        ),
                                )
                                .child(
                                    Button::new("unlock-gamma-btn")
                                        .compact()
                                        .small()
                                        .custom(unlock_style)
                                        .border_1()
                                        .border_color(unlock_border)
                                        .label(if props.uac_in_progress {
                                            "Authorizing..."
                                        } else if unlocked {
                                            "Unlocked"
                                        } else {
                                            "Unlock"
                                        })
                                        .disabled(unlocked || props.uac_in_progress)
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_unlock_gamma(this, window, cx);
                                        })),
                                ),
                        )
                        .when_some(props.gamma_notice, |this, notice| {
                            this.child(
                                div()
                                    .px(theme::space_12())
                                    .py(theme::space_8())
                                    .rounded(theme::radius_control())
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::accent_warm())
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_primary())
                                    .child(SharedString::from(notice.to_owned())),
                            )
                        }),
                ),
        )
}

/// Callback table wired by `LumosFlyoutView`.
pub(crate) struct SettingsCallbacks<V: 'static> {
    pub on_schedule_mode: fn(&mut V, ScheduleMode, &mut Window, &mut Context<V>),
    pub on_apply_solar: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_apply_manual: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_toggle_fullscreen: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_toggle_autostart: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_set_rule_action: fn(&mut V, AppRuleAction, &mut Window, &mut Context<V>),
    pub on_add_rule_input: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_add_running_app: fn(&mut V, String, &mut Window, &mut Context<V>),
    pub on_refresh_apps: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_toggle_existing_rule: fn(&mut V, String, &mut Window, &mut Context<V>),
    pub on_remove_rule: fn(&mut V, String, &mut Window, &mut Context<V>),
    pub on_unlock_gamma: fn(&mut V, &mut Window, &mut Context<V>),
}
