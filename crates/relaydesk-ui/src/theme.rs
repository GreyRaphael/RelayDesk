use nsh_core::{element::Os, prelude::*};

/// Semantic color palette supporting Light and Dark modes across Desktop & Android.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Rgba,
    pub surface: Rgba,
    pub surface_alt: Rgba,
    pub border: Rgba,
    pub fg: Rgba,
    pub fg_hex: &'static str,
    pub muted: Rgba,
    pub muted_hex: &'static str,
    pub primary: Rgba,
    pub primary_fg: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
    pub danger: Rgba,
    pub danger_bg: Rgba,
    pub badge_bg: Rgba,
    pub toolbar_bg: Rgba,
    pub toolbar_border: Rgba,
    pub canvas_bg: Rgba,
}

impl Palette {
    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self {
                bg: rgb(0x0f172a),
                surface: rgb(0x1e293b),
                surface_alt: rgb(0x162033),
                border: rgb(0x334155),
                fg: rgb(0xf8fafc),
                fg_hex: "#f8fafc",
                muted: rgb(0x94a3b8),
                muted_hex: "#94a3b8",
                primary: rgb(0x3b82f6),
                primary_fg: rgb(0xffffff),
                success: rgb(0x22c55e),
                warning: rgb(0xf59e0b),
                danger: rgb(0xef4444),
                danger_bg: rgb(0x3b1820),
                badge_bg: rgb(0x273549),
                toolbar_bg: rgb(0x111827),
                toolbar_border: rgb(0x263244),
                canvas_bg: rgb(0x090d16),
            }
        } else {
            Self {
                bg: rgb(0xf4f6fa),
                surface: rgb(0xffffff),
                surface_alt: rgb(0xf8fafc),
                border: rgb(0xe2e8f0),
                fg: rgb(0x0f172a),
                fg_hex: "#0f172a",
                muted: rgb(0x64748b),
                muted_hex: "#64748b",
                primary: rgb(0x2563eb),
                primary_fg: rgb(0xffffff),
                success: rgb(0x16a34a),
                warning: rgb(0xd97706),
                danger: rgb(0xdc2626),
                danger_bg: rgb(0xfee2e2),
                badge_bg: rgb(0xeff4fb),
                toolbar_bg: rgb(0x18212f),
                toolbar_border: rgb(0x2a3648),
                canvas_bg: rgb(0x0b0f17),
            }
        }
    }
}

pub fn is_mobile() -> bool {
    matches!(os(), Os::Android | Os::Ios)
}

/// Compact pill button styled to match RelayDesk's clean flat aesthetic.
pub fn action_btn(
    label: impl IntoReactive<SharedString>,
    bg: impl IntoReactive<AdaptiveColor>,
    fg: impl IntoReactive<AdaptiveColor>,
    border: Option<Rgba>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let mut v = view()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .px(px(10.0))
        .h(px(32.0))
        .rounded(px(8.0))
        .bg(bg)
        .active(|s| s.opacity(0.75))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        );
    if let Some(b) = border {
        v = v.border_1().border_color(b);
    }
    v
}

/// Compact toolbar pill button used on the dark remote viewer chrome.
pub fn toolbar_btn(
    label: impl IntoReactive<SharedString>,
    active: bool,
    danger: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let bg = if danger {
        rgb(0xdc2626)
    } else if active {
        rgb(0x2563eb)
    } else {
        rgb(0x243044)
    };
    view()
        .flex_row()
        .items_center()
        .justify_center()
        .px(px(9.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .bg(bg)
        .active(|s| s.opacity(0.75))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(0xf8fafc)),
        )
}

/// Small inline status badge.
pub fn badge(label: impl Into<SharedString>, bg: Rgba, fg: Rgba) -> impl IntoElement {
    view()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(999.0))
        .bg(bg)
        .child(
            text(label.into())
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
}

/// Fine-grained reactive single-line text input that never remounts on theme or language switches.
pub fn styled_input(
    value: Signal<String>,
    placeholder: impl IntoReactive<String>,
    masked: bool,
    dark: Signal<bool>,
) -> Input {
    nsh_base::input()
        .value(move || value.get())
        .placeholder(placeholder)
        .placeholder_color(move || Hsla::from(Palette::for_dark(dark.get()).muted))
        .caret_color(move || Hsla::from(Palette::for_dark(dark.get()).primary))
        .masked(masked)
        .h(px(36.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(move || Palette::for_dark(dark.get()).surface_alt)
        .border_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .text_size(px(13.0))
        .text_color(move || Palette::for_dark(dark.get()).fg)
        .on_change(move |s: &str| value.set(s.to_owned()))
}

/// Shared label + input field block used across login and settings forms.
pub fn labeled_field(
    label: impl IntoReactive<SharedString>,
    field: Input,
    dark: Signal<bool>,
) -> impl IntoElement {
    view()
        .gap_1()
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || Palette::for_dark(dark.get()).muted),
        )
        .child(field)
}

/// Clean styled on/off toggle switch.
pub fn toggle_row(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    checked: bool,
    pal: Palette,
    on_toggle: impl Fn(bool) + 'static,
) -> impl IntoElement {
    let track_bg = if checked { pal.primary } else { pal.border };
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .py(px(6.0))
        .child(
            view()
                .flex_1()
                .gap(px(2.0))
                .child(
                    text(title.into())
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.fg),
                )
                .children(subtitle.map(|sub| {
                    text(sub)
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                })),
        )
        .child(
            view()
                .w(px(42.0))
                .h(px(24.0))
                .p(px(2.0))
                .rounded(px(999.0))
                .bg(track_bg)
                .flex_row()
                .items_center()
                .when(checked, |v| v.justify_end())
                .when(!checked, |v| v.justify_start())
                .active(|s| s.opacity(0.8))
                .role(AccessibilityRole::Switch)
                .on_press(move |_: &PressEvent| on_toggle(!checked))
                .child(view().size(px(20.0)).rounded(px(999.0)).bg(rgb(0xffffff))),
        )
}
