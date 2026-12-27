use crate::icons::{Icon, icon_view};
use nsh_core::{element::Os, prelude::*};

/// Strict 2-weight cross-platform typography scale:
/// Windows 10 `Microsoft YaHei UI` and many Linux CJK fonts only ship native
/// Regular (400) and Bold (700) cuts. Avoiding 500 (Medium) / 600 (Semibold)
/// prevents DirectWrite and Pango from snapping Latin vs CJK glyphs to different
/// weights on the same line.
pub const WEIGHT_REGULAR: FontWeight = FontWeight::NORMAL;
pub const WEIGHT_HEADING: FontWeight = FontWeight::BOLD;

/// Adaptive colors for static hover/focus style rules so runtime Light <-> Dark
/// switches immediately update without stale `get_untracked()` captures.
pub const ADAPTIVE_HOVER_SURFACE: AdaptiveColor = AdaptiveColor::rgb(0xf1f5f9, 0x283548);
pub const ADAPTIVE_INPUT_HOVER_BORDER: AdaptiveColor = AdaptiveColor::rgb(0x64748b, 0x94a3b8);
pub const ADAPTIVE_INPUT_FOCUS_BORDER: AdaptiveColor = AdaptiveColor::rgb(0x2563eb, 0x3b82f6);

/// Semantic color palette supporting Light and Dark modes across Desktop & Android.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Rgba,
    pub surface: Rgba,
    pub surface_alt: Rgba,
    pub hover_surface: Rgba,
    pub border: Rgba,
    pub fg: Rgba,
    pub muted: Rgba,
    pub primary: Rgba,
    pub primary_hover: Rgba,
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
                hover_surface: rgb(0x283548),
                border: rgb(0x334155),
                fg: rgb(0xf8fafc),
                muted: rgb(0x94a3b8),
                primary: rgb(0x3b82f6),
                primary_hover: rgb(0x2563eb),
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
                hover_surface: rgb(0xf1f5f9),
                border: rgb(0xe2e8f0),
                fg: rgb(0x0f172a),
                muted: rgb(0x64748b),
                primary: rgb(0x2563eb),
                primary_hover: rgb(0x1d4ed8),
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

/// Floating desktop tooltip bubble rendered by NSH's native overlay engine.
pub fn tip(label: impl IntoReactive<SharedString>) -> AnyElement {
    view()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(rgb(0x0f172a))
        .border_1()
        .border_color(rgb(0x334155))
        .shadow_md()
        .child(
            text(label)
                .text_size(px(11.5))
                .text_color(rgb(0xf8fafc)),
        )
        .into_element()
}

/// Compact pill button with pointer cursor, hover highlight, and active feedback.
pub fn action_btn(
    label: impl IntoReactive<SharedString>,
    bg: impl IntoReactive<AdaptiveColor>,
    fg: impl IntoReactive<AdaptiveColor>,
    border: Option<Rgba>,
    on_press: impl Fn() + 'static,
) -> View {
    let mut v = view()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .px(px(11.0))
        .h(px(32.0))
        .rounded(px(8.0))
        .bg(bg)
        .cursor(Cursor::Pointer)
        .hover(|s| s.opacity(0.88))
        .active(|s| s.opacity(0.72))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(WEIGHT_REGULAR)
                .text_color(fg),
        );
    if let Some(b) = border {
        v = v.border_1().border_color(b);
    } else {
        v = v.shadow_xs();
    }
    v
}

/// Compact dark toolbar button with crisp color hover & pointer cursor.
pub fn toolbar_btn(
    label: impl IntoReactive<SharedString>,
    active: bool,
    danger: bool,
    on_press: impl Fn() + 'static,
) -> View {
    let (bg, hover_bg) = if danger {
        (rgb(0xdc2626), rgb(0xef4444))
    } else if active {
        (rgb(0x2563eb), rgb(0x3b82f6))
    } else {
        (rgb(0x243044), rgb(0x334155))
    };
    view()
        .focusable(false)
        .flex_row()
        .items_center()
        .justify_center()
        .px(px(9.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .bg(bg)
        .cursor(Cursor::Pointer)
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.75))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(WEIGHT_REGULAR)
                .text_color(rgb(0xf8fafc)),
        )
}

/// Dark toolbar button with leading vector icon + short label.
pub fn toolbar_icon_btn(
    icon: Icon,
    label: impl IntoReactive<SharedString>,
    active: bool,
    danger: bool,
    on_press: impl Fn() + 'static,
) -> View {
    let (bg, hover_bg) = if danger {
        (rgb(0xdc2626), rgb(0xef4444))
    } else if active {
        (rgb(0x2563eb), rgb(0x3b82f6))
    } else {
        (rgb(0x243044), rgb(0x334155))
    };
    view()
        .focusable(false)
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .px(px(9.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .bg(bg)
        .cursor(Cursor::Pointer)
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.75))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(icon_view(icon, 13.5, rgb(0xf8fafc)))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(WEIGHT_REGULAR)
                .text_color(rgb(0xf8fafc)),
        )
}

/// Square icon-only dark toolbar button with tooltip & accessibility label.
pub fn toolbar_square_icon_btn(
    icon: Icon,
    active: bool,
    tooltip_text: &'static str,
    on_press: impl Fn() + 'static,
) -> View {
    let (bg, hover_bg) = if active {
        (rgb(0x2563eb), rgb(0x3b82f6))
    } else {
        (rgb(0x243044), rgb(0x334155))
    };
    view()
        .focusable(false)
        .size(px(28.0))
        .rounded(px(6.0))
        .bg(bg)
        .items_center()
        .justify_center()
        .cursor(Cursor::Pointer)
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.75))
        .tooltip(tip(tooltip_text))
        .role(AccessibilityRole::Button)
        .label(tooltip_text)
        .on_press(move |_: &PressEvent| on_press())
        .child(icon_view(icon, 14.0, rgb(0xf8fafc)))
}

/// Square icon button with pointer cursor, subtle hover surface, and optional tooltip.
pub fn icon_btn(
    icon: Icon,
    icon_size: f32,
    color: impl IntoReactive<AdaptiveColor>,
    hover_bg: Rgba,
    tooltip_text: Option<&'static str>,
    on_press: impl Fn() + 'static,
) -> View {
    let mut btn = view()
        .size(px(30.0))
        .rounded(px(7.0))
        .items_center()
        .justify_center()
        .cursor(Cursor::Pointer)
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.65))
        .role(AccessibilityRole::Button)
        .on_press(move |_: &PressEvent| on_press())
        .child(icon_view(icon, icon_size, color));
    if let Some(t) = tooltip_text {
        btn = btn.tooltip(tip(t)).label(t);
    }
    btn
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
                .font_weight(WEIGHT_REGULAR)
                .text_color(fg),
        )
}

/// Fine-grained reactive single-line text input with hover & focus border feedback.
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
        .hover(|s| s.border_color(ADAPTIVE_INPUT_HOVER_BORDER))
        .focus(|s| s.border_color(ADAPTIVE_INPUT_FOCUS_BORDER))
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
                .font_weight(WEIGHT_REGULAR)
                .text_color(move || Palette::for_dark(dark.get()).muted),
        )
        .child(field)
}

/// Clean styled on/off toggle switch with pointer cursor & elevated thumb.
pub fn toggle_row(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    checked: bool,
    pal: Palette,
    on_toggle: impl Fn(bool) + 'static,
) -> impl IntoElement {
    let title: SharedString = title.into();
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
                    text(title.clone())
                        .text_size(px(13.0))
                        .font_weight(WEIGHT_REGULAR)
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
                .cursor(Cursor::Pointer)
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.75))
                .role(AccessibilityRole::Switch)
                .label(title)
                .accessibility_state(AccessibilityState {
                    checked: Some(if checked {
                        nsh_core::Checked::True
                    } else {
                        nsh_core::Checked::False
                    }),
                    ..Default::default()
                })
                .on_press(move |_: &PressEvent| on_toggle(!checked))
                .child(
                    view()
                        .size(px(20.0))
                        .rounded(px(999.0))
                        .bg(rgb(0xffffff))
                        .shadow_xs(),
                ),
        )
}
