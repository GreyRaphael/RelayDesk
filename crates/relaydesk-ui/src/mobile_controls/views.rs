//! Mobile remote-session overlays, shortcut/IME bar, virtual mouse controls, and glass dock.

use super::ime::{IME_CENTER, IME_GRID, LiveImeAction, LiveImeResult, MobileLiveImeState};
use super::touch_router::{MobileTouchUiState, MobileWidgetKind};
use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn};
use nsh_core::{KeyboardDismissMode, KeyboardTaps, TouchEvent, element::Selection, prelude::*};
use relaydesk_proto::{ControlMsg, UnifiedKeyCode};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

// ---------------------------------------------------------------------------
// 3. Helper to collect & consume virtual modifier keys
// ---------------------------------------------------------------------------

fn active_virtual_mods(tab: &SessionTab) -> Vec<UnifiedKeyCode> {
    let mut mods = Vec::new();
    if tab.mobile.virtual_ctrl.get_untracked() {
        mods.push(UnifiedKeyCode::ControlLeft);
    }
    if tab.mobile.virtual_alt.get_untracked() {
        mods.push(UnifiedKeyCode::AltLeft);
    }
    if tab.mobile.virtual_shift.get_untracked() {
        mods.push(UnifiedKeyCode::ShiftLeft);
    }
    if tab.mobile.virtual_meta.get_untracked() {
        mods.push(UnifiedKeyCode::MetaLeft);
    }
    mods
}

fn clear_virtual_mods(tab: &SessionTab) {
    tab.mobile.virtual_ctrl.set(false);
    tab.mobile.virtual_alt.set(false);
    tab.mobile.virtual_shift.set(false);
    tab.mobile.virtual_meta.set(false);
}

fn send_with_virtual_mods(tab: &SessionTab, key: UnifiedKeyCode) {
    let mut chord = active_virtual_mods(tab);
    chord.push(key);
    tab.handle.send_key_combo(chord);
    clear_virtual_mods(tab);
}

pub fn activate_mobile_input(tab: &SessionTab) {
    tab.clear_transient_overlays();
    tab.mobile.mobile_input_active.set(true);
}

/// Clear active mobile input state, virtual modifiers, and Fn row without calling
/// `dismiss_keyboard()` (for keyboard-hide sync or switching directly into the terminal).
pub fn reset_mobile_input_state(tab: &SessionTab) {
    tab.mobile.mobile_input_active.set(false);
    tab.mobile.mobile_keys_fn.set(false);
    clear_virtual_mods(tab);
}

pub fn deactivate_mobile_input(tab: &SessionTab) {
    reset_mobile_input_state(tab);
    dismiss_keyboard();
}

/// Clear mobile Files drawer and any open inline rename bar cleanly.
pub fn close_files_drawer(tab: &SessionTab) {
    tab.files.show_files.set(false);
    tab.files.renaming_path.set(None);
    tab.files.rename_text.set(String::new());
}

/// Reset transient mobile overlays, input state, and keyboard on disconnect so the
/// Disconnected card & Close button are never covered.
pub fn clear_mobile_overlays_on_disconnect(tab: &SessionTab) {
    deactivate_mobile_input(tab);
    tab.clear_transient_overlays();
    tab.term.terminal_mode.set(TerminalMode::Closed);
    close_files_drawer(tab);
}

// ---------------------------------------------------------------------------
// 4. Top Shortcut Bar + Live Android IME Strip (RustDesk-style Input Active)
// ---------------------------------------------------------------------------

/// Top dark translucent shortcut bar (Input Active):
/// - Mounts an auto-focused 3-line multiline hidden Android `input()` so Gboard / Chinese IME
///   streams live, Backspace works reliably without pasting, and Android keyboard built-in
///   Left / Right / Up / Down arrow keys work seamlessly via caret tracking.
/// - Every horizontal scroll row uses `KeyboardTaps::Always` + `focusable(false)` pills so
///   tapping `Ctrl`, `Alt`, `Shift`, `Win`, `Fn`, etc. NEVER dismisses the keyboard or exits
///   input mode!
pub fn mobile_shortcut_and_ime_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let input_ref = element_ref();
    let ime_engine = Rc::new(RefCell::new(MobileLiveImeState::default()));
    let sel_timer_seq = Rc::new(Cell::new(0u64));
    let input_owner = Owner::current();

    let t_bar = tab.clone();
    let st_bar = st.clone();

    let ime_change = Rc::clone(&ime_engine);
    let t_change = tab.clone();
    let ime_comp = Rc::clone(&ime_engine);
    let t_comp = tab.clone();
    let ime_key = Rc::clone(&ime_engine);
    let t_key = tab.clone();
    let ime_sel = Rc::clone(&ime_engine);
    let seq_sel = Rc::clone(&sel_timer_seq);
    let t_sel = tab.clone();
    let ime_sub = Rc::clone(&ime_engine);
    let t_sub = tab.clone();
    let ime_reset_eff = Rc::clone(&ime_engine);
    let t_eff = tab.clone();

    // Reset sentinel engine whenever Input Active turns on.
    effect(move || {
        if t_eff.mobile.mobile_input_active.get() {
            ime_reset_eff.borrow_mut().reset();
            input_ref.focus();
        }
    });

    let apply_actions = move |tab: &SessionTab,
                              ime: &Rc<RefCell<MobileLiveImeState>>,
                              res: LiveImeResult| {
        let mut consumed_mods = false;
        for act in res.actions {
            match act {
                LiveImeAction::Text(s) => tab.handle.send_text(s),
                LiveImeAction::KeyCombo(chord) => {
                    if chord.len() > 1 {
                        consumed_mods = true;
                    }
                    tab.handle.send_key_combo(chord);
                }
            }
        }
        if consumed_mods {
            clear_virtual_mods(tab);
        }
        if let Some(reset_text) = res.reset_text {
            let captured_reset_gen = ime.borrow().reset_gen();
            // Select the entire current EditText range (clamped to `edit.length()` in Android's
            // `InputBox.java:1058`) so any keystroke typed before this batch lands is replaced
            // cleanly instead of leaving trailing characters after the sentinel grid.
            input_ref.set_selection(0, i32::MAX as u32);
            input_ref.insert_text(reset_text);
            input_ref.set_selection(IME_CENTER, IME_CENTER);
            let ime_fb = Rc::clone(ime);
            let t_fb = tab.clone();
            input_owner.run(|| {
                set_timeout(Duration::from_millis(800), move || {
                    if !t_fb.mobile.mobile_input_active.get_untracked()
                        || t_fb.closing.load(Ordering::Acquire)
                    {
                        return;
                    }
                    ime_fb.borrow_mut().expire_pending_reset(captured_reset_gen);
                });
            });
        }
    };

    view()
        .w_full()
        .relative()
        .pt_safe_area_plus(px(4.0))
        .pb(px(6.0))
        .px(px(6.0))
        .bg(rgba(0x090d16e0))
        .border_b_1()
        .border_color(rgba(0xffffff1a))
        // Live hidden 3-line multiline Android soft-keyboard input (mounted by caller's `when`
        // only in Input Active state, wide enough so the 3 sentinel lines never wrap,
        // click-through & nearly invisible).
        .child({
            let t_c = t_change.clone();
            let ic = Rc::clone(&ime_change);
            let t_cp = t_comp.clone();
            let icp = Rc::clone(&ime_comp);
            let t_k = t_key.clone();
            let ik = Rc::clone(&ime_key);
            let t_sl = t_sel.clone();
            let isl = Rc::clone(&ime_sel);
            let ssl = Rc::clone(&seq_sel);
            let isb = Rc::clone(&ime_sub);
            let t_s = t_sub.clone();
            view()
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .w(px(140.0))
                .h(px(72.0))
                .opacity(0.01)
                .overflow_hidden()
                .pointer_events(PointerEvents::None)
                .child(
                    nsh_core::element::input()
                        .element_ref(&input_ref)
                        .w(px(140.0))
                        .h(px(72.0))
                        .multiline(true)
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .value(IME_GRID.to_string())
                        .selected_range((IME_CENTER, IME_CENTER))
                        .auto_focus(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_change(move |txt: &str| {
                            let mods = active_virtual_mods(&t_c);
                            let res = ic.borrow_mut().on_change(txt, &mods);
                            apply_actions(&t_c, &ic, res);
                        })
                        .on_composition_change(move |c: &Composition| {
                            let mods = active_virtual_mods(&t_cp);
                            let res = icp.borrow_mut().on_composition_change(c.composing, &mods);
                            apply_actions(&t_cp, &icp, res);
                        })
                        .on_key_press(move |k: &str| {
                            let mods = active_virtual_mods(&t_k);
                            let acts = ik.borrow_mut().on_key_press(k, &mods);
                            apply_actions(
                                &t_k,
                                &ik,
                                LiveImeResult {
                                    actions: acts,
                                    reset_text: None,
                                },
                            );
                        })
                        .on_selection_change(move |sel: &Selection| {
                            let sel_val = *sel;
                            let captured_gen = isl.borrow().edit_gen();
                            let next_seq = ssl.get().wrapping_add(1);
                            ssl.set(next_seq);
                            let isl_t = Rc::clone(&isl);
                            let ssl_t = Rc::clone(&ssl);
                            let t_t = t_sl.clone();
                            input_owner.run(|| {
                                set_timeout(Duration::from_millis(16), move || {
                                    if ssl_t.get() != next_seq
                                        || !t_t.mobile.mobile_input_active.get_untracked()
                                        || t_t.closing.load(Ordering::Acquire)
                                    {
                                        return;
                                    }
                                    let mods = active_virtual_mods(&t_t);
                                    if let Some((act, recenter)) = isl_t
                                        .borrow_mut()
                                        .resolve_selection_arrow(captured_gen, sel_val, &mods)
                                    {
                                        apply_actions(
                                            &t_t,
                                            &isl_t,
                                            LiveImeResult {
                                                actions: vec![act],
                                                reset_text: None,
                                            },
                                        );
                                        input_ref.set_selection(recenter, recenter);
                                    }
                                });
                            });
                        })
                        .on_submit(move |_: &str| {
                            isb.borrow_mut().on_submit();
                            send_with_virtual_mods(&t_s, UnifiedKeyCode::Enter);
                        }),
                )
        })
        // Reactive shortcut keys & status strip
        .child(dynamic(move || {
            let tr = st_bar.tr();
            let input_active = t_bar.mobile.mobile_input_active.get();
            let ctrl = t_bar.mobile.virtual_ctrl.get();
            let alt = t_bar.mobile.virtual_alt.get();
            let shift = t_bar.mobile.virtual_shift.get();
            let meta = t_bar.mobile.virtual_meta.get();
            let fn_open = t_bar.mobile.mobile_keys_fn.get();

            let t_ctrl = t_bar.clone();
            let t_alt = t_bar.clone();
            let t_shift = t_bar.clone();
            let t_meta = t_bar.clone();
            let t_fn = t_bar.clone();
            let t_exit = t_bar.clone();
            let t_clip = t_bar.clone();
            let app_owner = st_bar.app_owner;

            let key_pill = |label: &'static str, active: bool, on_tap: Box<dyn Fn()>| {
                view()
                    .focusable(false)
                    .px(px(10.0))
                    .h(px(32.0))
                    .rounded(px(7.0))
                    .bg(if active { rgb(0x2563eb) } else { rgba(0xffffff16) })
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.75))
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| on_tap())
                    .child(
                        text(label)
                            .text_size(px(12.5))
                            .font_weight(WEIGHT_REGULAR)
                            .text_color(rgb(0xf8fafc)),
                    )
            };

            let send_key = |code: UnifiedKeyCode| -> Box<dyn Fn()> {
                let t = t_bar.clone();
                Box::new(move || send_with_virtual_mods(&t, code))
            };

            let send_combo = |keys: Vec<UnifiedKeyCode>| -> Box<dyn Fn()> {
                let t = t_bar.clone();
                Box::new(move || {
                    t.handle.send_key_combo(keys.clone());
                    clear_virtual_mods(&t);
                })
            };

            let ref_reopen = input_ref;

            view()
                .gap_2()
                // Input-active indicator bar (makes Active vs Inactive Input unmistakable)
                .children(input_active.then(|| {
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px(px(4.0))
                        .child(
                            view()
                                .focusable(false)
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .px(px(8.0))
                                .h(px(26.0))
                                .rounded(px(999.0))
                                .bg(rgba(0x2563eb33))
                                .border_1()
                                .border_color(rgba(0x3b82f688))
                                .on_press(move |_: &PressEvent| ref_reopen.focus())
                                .child(icon_view(Icon::Keyboard, 13.0, rgb(0x93c5fd)))
                                .child(
                                    text(tr.mobile_input_active_badge())
                                        .text_size(px(11.5))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xdbeafe)),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    view()
                                        .focusable(false)
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .px(px(8.0))
                                        .h(px(26.0))
                                        .rounded(px(6.0))
                                        .bg(rgba(0xffffff18))
                                        .on_press(move |_: &PressEvent| {
                                            let h = t_clip.handle.clone();
                                            app_owner.run(|| {
                                                spawn(async move {
                                                    let txt = clipboard_text().await;
                                                    if !txt.is_empty() {
                                                        h.send_text(txt);
                                                    }
                                                });
                                            });
                                        })
                                        .child(icon_view(Icon::Clipboard, 13.0, rgb(0xe2e8f0)))
                                        .child(
                                            text(tr.send_clipboard())
                                                .text_size(px(11.5))
                                                .text_color(rgb(0xe2e8f0)),
                                        ),
                                )
                                .child(
                                    view()
                                        .focusable(false)
                                        .px(px(10.0))
                                        .h(px(26.0))
                                        .rounded(px(6.0))
                                        .bg(rgb(0x2563eb))
                                        .items_center()
                                        .justify_center()
                                        .on_press(move |_: &PressEvent| {
                                            deactivate_mobile_input(&t_exit);
                                        })
                                        .child(
                                            text(tr.mobile_exit_input())
                                                .text_size(px(11.5))
                                                .font_weight(WEIGHT_HEADING)
                                                .text_color(rgb(0xffffff)),
                                        ),
                                ),
                        )
                }))
                // Row 1: exact focused shortcut strip with `KeyboardTaps::Always` so tapping any
                // modifier or shortcut key NEVER dismisses the Android soft keyboard!
                // Ctrl | Alt | Shift | Win | Esc | Tab | Home | End | PageUp | PageDown | Ctrl+A | Ctrl+C | Ctrl+V | Fn
                .child(
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(key_pill(
                                    "Ctrl",
                                    ctrl,
                                    Box::new(move || t_ctrl.mobile.virtual_ctrl.update(|v| *v = !*v)),
                                ))
                                .child(key_pill(
                                    "Alt",
                                    alt,
                                    Box::new(move || t_alt.mobile.virtual_alt.update(|v| *v = !*v)),
                                ))
                                .child(key_pill(
                                    "Shift",
                                    shift,
                                    Box::new(move || t_shift.mobile.virtual_shift.update(|v| *v = !*v)),
                                ))
                                .child(key_pill(
                                    "Win",
                                    meta,
                                    Box::new(move || t_meta.mobile.virtual_meta.update(|v| *v = !*v)),
                                ))
                                .child(key_pill("Esc", false, send_key(UnifiedKeyCode::Escape)))
                                .child(key_pill("Tab", false, send_key(UnifiedKeyCode::Tab)))
                                .child(key_pill("Home", false, send_key(UnifiedKeyCode::Home)))
                                .child(key_pill("End", false, send_key(UnifiedKeyCode::End)))
                                .child(key_pill("PageUp", false, send_key(UnifiedKeyCode::PageUp)))
                                .child(key_pill(
                                    "PageDown",
                                    false,
                                    send_key(UnifiedKeyCode::PageDown),
                                ))
                                .child(key_pill(
                                    "Ctrl+A",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyA,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Ctrl+C",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyC,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Ctrl+V",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyV,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Fn",
                                    fn_open,
                                    Box::new(move || {
                                        t_fn.mobile.mobile_keys_fn.update(|v| *v = !*v);
                                    }),
                                )),
                        ),
                )
                // Optional Row 2 (RustDesk-style Fn toggle): F1..F12
                .children(fn_open.then(|| {
                    let fkeys = [
                        ("F1", UnifiedKeyCode::F1),
                        ("F2", UnifiedKeyCode::F2),
                        ("F3", UnifiedKeyCode::F3),
                        ("F4", UnifiedKeyCode::F4),
                        ("F5", UnifiedKeyCode::F5),
                        ("F6", UnifiedKeyCode::F6),
                        ("F7", UnifiedKeyCode::F7),
                        ("F8", UnifiedKeyCode::F8),
                        ("F9", UnifiedKeyCode::F9),
                        ("F10", UnifiedKeyCode::F10),
                        ("F11", UnifiedKeyCode::F11),
                        ("F12", UnifiedKeyCode::F12),
                    ];
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .children(fkeys.into_iter().map(|(lbl, code)| {
                                    key_pill(lbl, false, send_key(code))
                                })),
                        )
                }))
        }))
}

// ---------------------------------------------------------------------------
// 5. Floating Virtual Mouse Widgets (Right Scroll Capsule + Bottom L/R)
// ---------------------------------------------------------------------------

/// Right-edge RustDesk-style floating mouse wheel pill (`∧` / `≡` / `∨`) + bottom
/// translucent Left/Right click buttons (matches `img01.jpg` & `img02.jpg`).
/// Mounted as a sibling of `video_surface` so touches never bleed onto the canvas.
pub fn mobile_floating_virtual_mouse(
    _st: AppState,
    tab: SessionTab,
    touch_ui: MobileTouchUiState,
) -> impl IntoElement {
    let off_sig = tab.mobile.mobile_wheel_offset_y;
    let bounds_sig = tab.canvas_bounds;
    let t_wheel_vis = tab.clone();
    let t_wheel_cleanup = tab.clone();
    let ui_wheel_cleanup = touch_ui.clone();
    let ui_wheel_up = touch_ui.clone();
    let ui_wheel_mid = touch_ui.clone();
    let ui_wheel_down = touch_ui.clone();
    let t_wheel_up = tab.clone();
    let t_wheel_mid = tab.clone();
    let t_wheel_down = tab.clone();

    let t_lr_vis = tab.clone();
    let t_lr_cleanup = tab.clone();
    let ui_lr_cleanup = touch_ui.clone();
    let ui_left = touch_ui.clone();
    let ui_right = touch_ui.clone();
    let t_left = tab.clone();
    let t_right = tab.clone();

    let up_active = touch_ui.up_active;
    let mid_active = touch_ui.mid_active;
    let down_active = touch_ui.down_active;
    let left_active = touch_ui.left_active;
    let right_active = touch_ui.right_active;

    view()
        .absolute()
        .inset_0()
        .pointer_events(PointerEvents::BoxNone)
        // Right-edge sleek translucent capsule wheel (`^` / `≡` / `v`), dynamically centered
        // for BOTH portrait and landscape screens (never clipped off-screen!).
        .child(when(
            move || t_wheel_vis.mobile.mobile_show_virtual_mouse.get(),
            move || {
                let tc = t_wheel_cleanup.clone();
                let uic = ui_wheel_cleanup.clone();
                // Stop continuous scroll loops and clear wheel pointers whenever the wheel
                // capsule itself unmounts (including toggling it off while L/R stay mounted).
                cleanup(move || {
                    uic.release_wheel(&tc);
                });
                let tu = t_wheel_up.clone();
                let uiu = ui_wheel_up.clone();
                let tm = t_wheel_mid.clone();
                let uim = ui_wheel_mid.clone();
                let td = t_wheel_down.clone();
                let uid = ui_wheel_down.clone();
                view()
                    .absolute()
                    .right(px(10.0))
                    .top(move || {
                        let (_, ch) = bounds_sig.get();
                        let wheel_h = 126.0;
                        let center_y = ((ch - wheel_h) * 0.5).max(12.0);
                        let max_y = (ch - wheel_h - 12.0).max(12.0);
                        px((center_y + off_sig.get()).clamp(12.0, max_y))
                    })
                    .w(px(42.0))
                    .rounded(px(21.0))
                    .bg(rgba(0x0f172ab8))
                    .backdrop_blur(px(12.0))
                    .border_1()
                    .border_color(rgba(0xffffff38))
                    .shadow_lg()
                    .overflow_hidden()
                    // Scroll Up (`∧`, tap or hold for continuous scroll)
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if up_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .border_b_1()
                            .border_color(rgba(0xffffff22))
                            .on_touch(move |ev: &TouchEvent| {
                                uiu.dispatch_touch(&tu, Some(MobileWidgetKind::WheelUp), ev);
                            })
                            .child(icon_view(Icon::ChevronUp, 20.0, rgb(0xf1f5f9))),
                    )
                    // Middle grip (`≡`): quick tap = middle click, vertical drag = reposition pill
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if mid_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .border_b_1()
                            .border_color(rgba(0xffffff22))
                            .on_touch(move |ev: &TouchEvent| {
                                uim.dispatch_touch(&tm, Some(MobileWidgetKind::WheelGrip), ev);
                            })
                            .child(icon_view(Icon::Grip, 18.0, rgb(0xcbd5e1))),
                    )
                    // Scroll Down (`∨`, tap or hold for continuous scroll)
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if down_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .on_touch(move |ev: &TouchEvent| {
                                uid.dispatch_touch(&td, Some(MobileWidgetKind::WheelDown), ev);
                            })
                            .child(icon_view(Icon::ChevronDown, 20.0, rgb(0xf1f5f9))),
                    )
            },
        ))
        // Optional bottom-center floating L / R buttons (off by default to keep Windows taskbar unobstructed;
        // toggleable inside Mouse Mode sheet for one-handed hold-drag!)
        .child(when(
            move || {
                t_lr_vis.mobile.mobile_show_lr_buttons.get()
                    && !t_lr_vis.mobile.mobile_input_active.get()
                    && !t_lr_vis.mobile.mobile_gesture_help.get()
                    && !t_lr_vis.mobile.mobile_more_menu.get()
            },
            move || {
                let tc = t_lr_cleanup.clone();
                let uic = ui_lr_cleanup.clone();
                // Always release held L/R remote mouse buttons if unmounted mid-hold.
                cleanup(move || {
                    uic.release_lr(&tc);
                });
                let tl = t_left.clone();
                let uil = ui_left.clone();
                let tr = t_right.clone();
                let uir = ui_right.clone();
                view()
                    .absolute()
                    .bottom_0()
                    .pb_safe_area_plus(px(70.0))
                    .left_0()
                    .right_0()
                    .items_center()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(
                        view()
                            .flex_row()
                            .gap(px(24.0))
                            .pointer_events(PointerEvents::BoxNone)
                            .child(
                                view()
                                    .w(px(54.0))
                                    .h(px(34.0))
                                    .rounded(px(999.0))
                                    .bg(move || {
                                        if left_active.get() {
                                            rgba(0x2563ebdd)
                                        } else {
                                            rgba(0x0f172ac0)
                                        }
                                    })
                                    .border_1()
                                    .border_color(rgba(0xffffff44))
                                    .shadow_md()
                                    .items_center()
                                    .justify_center()
                                    .on_touch(move |ev: &TouchEvent| {
                                        uil.dispatch_touch(&tl, Some(MobileWidgetKind::LeftBtn), ev);
                                    })
                                    .child(
                                        text("L")
                                            .text_size(px(12.5))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(rgb(0xf8fafc)),
                                    ),
                            )
                            .child(
                                view()
                                    .w(px(54.0))
                                    .h(px(34.0))
                                    .rounded(px(999.0))
                                    .bg(move || {
                                        if right_active.get() {
                                            rgba(0x2563ebdd)
                                        } else {
                                            rgba(0x0f172ac0)
                                        }
                                    })
                                    .border_1()
                                    .border_color(rgba(0xffffff44))
                                    .shadow_md()
                                    .items_center()
                                    .justify_center()
                                    .on_touch(move |ev: &TouchEvent| {
                                        uir.dispatch_touch(&tr, Some(MobileWidgetKind::RightBtn), ev);
                                    })
                                    .child(
                                        text("R")
                                            .text_size(px(12.5))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(rgb(0xf8fafc)),
                                    ),
                            ),
                    )
            },
        ))
}

// ---------------------------------------------------------------------------
// 6. Mouse Mode Gesture Help & Virtual Mouse Sheet (matches img02.jpg bottom)
// ---------------------------------------------------------------------------

pub fn mobile_gesture_help_sheet(st: AppState, tab: SessionTab) -> impl IntoElement {
    let tr = st.tr();
    let show_vm = tab.mobile.mobile_show_virtual_mouse.get();
    let show_lr = tab.mobile.mobile_show_lr_buttons.get();
    let zoom = tab.zoom.get();
    let pan_x = tab.pan_x.get();
    let pan_y = tab.pan_y.get();
    let can_reset_view = zoom > 1.02 || pan_x.abs() > 1.0 || pan_y.abs() > 1.0;
    let t_vm = tab.clone();
    let t_lr = tab.clone();
    let t_reset = tab.clone();
    let t_close = tab.clone();

    let checkbox_row = |checked: bool, label: &'static str, on_tap: Box<dyn Fn()>| {
        view()
            .flex_row()
            .items_center()
            .gap_2()
            .py(px(4.0))
            .role(AccessibilityRole::Checkbox)
            .accessibility_state(AccessibilityState {
                checked: Some(if checked {
                    nsh_core::Checked::True
                } else {
                    nsh_core::Checked::False
                }),
                ..Default::default()
            })
            .on_press(move |_: &PressEvent| on_tap())
            .child(
                view()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .bg(if checked {
                        rgb(0x2563eb)
                    } else {
                        rgba(0x00000000)
                    })
                    .border_1()
                    .border_color(if checked {
                        rgb(0x2563eb)
                    } else {
                        rgb(0x94a3b8)
                    })
                    .items_center()
                    .justify_center()
                    .children(checked.then(|| icon_view(Icon::Check, 13.0, rgb(0xffffff)))),
            )
            .child(
                text(label)
                    .text_size(px(13.0))
                    .font_weight(WEIGHT_REGULAR)
                    .text_color(rgb(0xf8fafc)),
            )
    };

    let gesture_card = |hint: &'static str, act: &'static str| {
        view()
            .flex_1()
            .p(px(8.0))
            .rounded(px(10.0))
            .bg(rgba(0xffffff0d))
            .border_1()
            .border_color(rgba(0xffffff14))
            .items_center()
            .gap(px(2.0))
            .child(
                text(hint)
                    .text_size(px(11.0))
                    .text_color(rgb(0x94a3b8)),
            )
            .child(
                text(act)
                    .text_size(px(12.5))
                    .font_weight(WEIGHT_HEADING)
                    .text_color(rgb(0xf8fafc)),
            )
    };

    view()
        .w_full()
        .px(px(14.0))
        .pt(px(12.0))
        .pb(px(12.0))
        .rounded(px(16.0))
        .bg(rgba(0x0f172af2))
        .border_1()
        .border_color(rgba(0xffffff26))
        .shadow_xl()
        .gap_2()
        // Header: Mouse Mode badge + Reset Zoom + close
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(12.0))
                        .h(px(32.0))
                        .rounded(px(999.0))
                        .bg(rgb(0x2563eb))
                        .child(icon_view(Icon::Mouse, 15.0, rgb(0xffffff)))
                        .child(
                            text(tr.mobile_mouse_mode())
                                .text_size(px(13.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(rgb(0xffffff)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .children(can_reset_view.then(|| {
                            let label = if zoom > 1.02 {
                                format!("{} ({:.1}x)", tr.mobile_reset_zoom(), zoom)
                            } else {
                                tr.mobile_reset_zoom().to_string()
                            };
                            action_btn(
                                label,
                                rgb(0x334155),
                                rgb(0xf8fafc),
                                None,
                                move || {
                                    t_reset.zoom.set(1.0);
                                    t_reset.pan_x.set(0.0);
                                    t_reset.pan_y.set(0.0);
                                    t_reset.sync_video_transform();
                                },
                            )
                        }))
                        .child(
                            view()
                                .size(px(30.0))
                                .rounded(px(8.0))
                                .bg(rgba(0xffffff14))
                                .items_center()
                                .justify_center()
                                .on_press(move |_: &PressEvent| {
                                    t_close.mobile.mobile_gesture_help.set(false);
                                })
                                .child(icon_view(Icon::Close, 15.0, rgb(0xe2e8f0))),
                        ),
                ),
        )
        // Compact toggle row: right scroll wheel & optional bottom L/R buttons
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_4()
                .child(checkbox_row(
                    show_vm,
                    tr.mobile_show_virtual_mouse(),
                    Box::new(move || t_vm.mobile.mobile_show_virtual_mouse.update(|v| *v = !*v)),
                ))
                .child(checkbox_row(
                    show_lr,
                    tr.mobile_show_lr_buttons(),
                    Box::new(move || t_lr.mobile.mobile_show_lr_buttons.update(|v| *v = !*v)),
                )),
        )
        // 2x3 Mouse Mode gesture legend
        .child(
            view()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(gesture_card(
                            tr.mobile_gesture_tap_hint(),
                            tr.mobile_gesture_tap_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_long_hint(),
                            tr.mobile_gesture_long_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_drag_hint(),
                            tr.mobile_gesture_drag_act(),
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(gesture_card(
                            tr.mobile_gesture_wheel_hint(),
                            tr.mobile_gesture_wheel_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_pan_hint(),
                            tr.mobile_gesture_pan_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_zoom_hint(),
                            tr.mobile_gesture_zoom_act(),
                        )),
                ),
        )
}

// ---------------------------------------------------------------------------
// 7. Mobile More Menu Sheet (`⋮`)
// ---------------------------------------------------------------------------

pub fn mobile_more_sheet(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let rtt = tab.rtt_ms.get();
    let fps = tab.fps.get();
    let preset = tab.quality_preset.get();
    let (rw, rh) = tab.remote_size.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();

    let st_back = st.clone();
    let t_back = tab.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;
    let t_info = tab.clone();
    let t_res = tab.clone();
    let t_qual = tab.clone();
    let t_idr = tab.clone();
    let t_cad = tab.clone();
    let t_zoom = tab.clone();
    let t_close = tab.clone();

    scroll()
        .w_full()
        .max_h(px(320.0))
        .rounded(px(16.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .child(
            view()
                .w_full()
                .px(px(14.0))
                .py(px(12.0))
                .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(format!("{title} · {rtt}ms · {:.0}fps ({rw}×{rh})", fps))
                        .text_size(px(12.5))
                        .font_weight(WEIGHT_HEADING)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .size(px(28.0))
                        .rounded(px(6.0))
                        .items_center()
                        .justify_center()
                        .on_press(move |_: &PressEvent| t_close.mobile.mobile_more_menu.set(false))
                        .child(icon_view(Icon::Close, 15.0, pal.muted)),
                ),
        )
        .children((displays.len() > 1).then(|| {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(displays.iter().map(|d| {
                    let idx = d.index;
                    let is_active = idx == active_disp;
                    let t_d = tab.clone();
                    action_btn(
                        tr.monitor_label(idx),
                        if is_active {
                            pal.primary
                        } else {
                            pal.surface_alt
                        },
                        if is_active { pal.primary_fg } else { pal.fg },
                        (!is_active).then_some(pal.border),
                        move || {
                            t_d.active_display.set(idx);
                            t_d.handle.select_display(idx);
                            t_d.mobile.mobile_more_menu.set(false);
                        },
                    )
                    .test_id(&format!("mobile-display-{idx}"))
                }))
        }))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(action_btn(
                    tr.mobile_back_devices(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_back.mobile.mobile_more_menu.set(false);
                        st_back.active_tab.set(None);
                    },
                ))
                .child(action_btn(
                    tr.resolution_title(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_res.mobile.mobile_more_menu.set(false);
                        t_res.show_conn_info.set(false);
                        t_res.show_res_menu.update(|v| *v = !*v);
                    },
                ))
                .child(action_btn(
                    tr.quality_short(preset),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        let next = preset.next();
                        t_qual.quality_preset.set(next);
                        t_qual.handle.set_quality_preset(next);
                    },
                ))
                .child(action_btn(
                    tr.conn_info_title(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_info.mobile.mobile_more_menu.set(false);
                        t_info.show_res_menu.set(false);
                        t_info.show_conn_info.update(|v| *v = !*v);
                    },
                ))
                .child(action_btn(
                    tr.viewer_keyframe(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_idr.handle.request_keyframe();
                        t_idr.mobile.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    tr.mobile_reset_zoom(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_zoom.zoom.set(1.0);
                        t_zoom.pan_x.set(0.0);
                        t_zoom.pan_y.set(0.0);
                        t_zoom.sync_video_transform();
                        t_zoom.mobile.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    "Ctrl+Alt+Del",
                    pal.surface_alt,
                    pal.warning,
                    Some(pal.border),
                    move || {
                        t_cad.handle.send_control(ControlMsg::SendCtrlAltDel);
                        t_cad.mobile.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    tr.viewer_disconnect(),
                    pal.danger_bg,
                    pal.danger,
                    None,
                    move || st_disc.close_session(disc_id),
                )),
        )
        )
}

// ---------------------------------------------------------------------------
// 8. RelayDesk Floating Dark-Glass Pill Dock & Collapse Button
// ---------------------------------------------------------------------------

/// Centered RelayDesk-style floating dark-glass pill dock with 6 high-frequency controls:
/// `⌨️` (Input Active toggle) | `🖱️` (Mouse Mode & wheel/L-R sheet) | `>_` (Terminal) |
/// `📁` (Files) | `⋮` (More: Status/Res/Quality/Back/Disconnect) | `⌄` (Collapse)
pub fn mobile_bottom_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let tr = st.tr();
    let input_active = tab.mobile.mobile_input_active.get();
    let gesture_open = tab.mobile.mobile_gesture_help.get();
    let term_open = tab.term.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.files.show_files.get();
    let more_open = tab.mobile.mobile_more_menu.get();

    let t_ime = tab.clone();
    let t_mouse = tab.clone();
    let t_term = tab.clone();
    let t_files = tab.clone();
    let t_more = tab.clone();
    let t_coll = tab.clone();

    let dock_icon = |icon: Icon, a11y: &'static str, active: bool, on_tap: Box<dyn Fn()>| {
        view()
            .w(px(44.0))
            .h(px(38.0))
            .rounded(px(999.0))
            .bg(if active {
                rgb(0x2563eb)
            } else {
                rgba(0x00000000)
            })
            .items_center()
            .justify_center()
            .role(AccessibilityRole::Button)
            .label(a11y)
            .on_press(move |_: &PressEvent| on_tap())
            .child(icon_view(
                icon,
                19.0,
                if active {
                    rgb(0xffffff)
                } else {
                    rgb(0xe2e8f0)
                },
            ))
    };

    view()
        .w_full()
        .pt(px(6.0))
        .pb_safe_area_plus(px(8.0))
        .items_center()
        .pointer_events(PointerEvents::BoxNone)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(999.0))
                .bg(rgba(0x0f172ad8))
                .backdrop_blur(px(14.0))
                .border_1()
                .border_color(rgba(0xffffff24))
                .shadow_xl()
                .child(dock_icon(
                    Icon::Keyboard,
                    tr.mobile_dock_activate_input(),
                    input_active,
                    Box::new(move || {
                        if t_ime.mobile.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_ime);
                        } else {
                            activate_mobile_input(&t_ime);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::Mouse,
                    tr.mobile_dock_mouse_mode(),
                    gesture_open,
                    Box::new(move || {
                        let next = !t_mouse.mobile.mobile_gesture_help.get_untracked();
                        t_mouse.clear_transient_overlays();
                        t_mouse.mobile.mobile_gesture_help.set(next);
                        if next && t_mouse.mobile.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_mouse);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::Terminal,
                    tr.mobile_dock_terminal(),
                    term_open,
                    Box::new(move || {
                        let next = if t_term.term.terminal_mode.get_untracked() == TerminalMode::Closed {
                            TerminalMode::Full
                        } else {
                            TerminalMode::Closed
                        };
                        if next != TerminalMode::Closed {
                            // Clear remote-desktop IME, modifiers, and Fn row without calling
                            // `dismiss_keyboard()`, which would race against `focus_terminal()`.
                            reset_mobile_input_state(&t_term);
                            t_term.clear_transient_overlays();
                        }
                        t_term.set_terminal_mode(next);
                    }),
                ))
                .child(dock_icon(
                    Icon::Folder,
                    tr.mobile_dock_files(),
                    files_open,
                    Box::new(move || {
                        let opening = !t_files.files.show_files.get_untracked();
                        if opening {
                            t_files.files.show_files.set(true);
                            deactivate_mobile_input(&t_files);
                            t_files.clear_transient_overlays();
                            if t_files.files.remote_entries.get_untracked().is_empty() {
                                t_files.files.files_loading.set(true);
                                t_files
                                    .handle
                                    .list_files(t_files.files.remote_path.get_untracked());
                            }
                        } else {
                            close_files_drawer(&t_files);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::MoreVertical,
                    tr.mobile_dock_more(),
                    more_open,
                    Box::new(move || {
                        let next = !t_more.mobile.mobile_more_menu.get_untracked();
                        t_more.clear_transient_overlays();
                        t_more.mobile.mobile_more_menu.set(next);
                        if next && t_more.mobile.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_more);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::ChevronDown,
                    tr.mobile_dock_collapse(),
                    false,
                    Box::new(move || {
                        t_coll.mobile.mobile_toolbar_expanded.set(false);
                        t_coll.mobile.mobile_gesture_help.set(false);
                        t_coll.mobile.mobile_more_menu.set(false);
                    }),
                )),
        )
}

/// Subtle translucent dark-glass expand pill shown at bottom-right when dock is collapsed.
pub fn mobile_floating_expand_button(st: AppState, tab: SessionTab) -> impl IntoElement {
    let t_exp = tab.clone();
    let lang = st.language;
    view()
        .absolute()
        .right(px(12.0))
        .bottom(px(14.0))
        .pb_safe_area()
        .child(
            view()
                .size(px(40.0))
                .rounded(px(999.0))
                .bg(rgba(0x0f172ad0))
                .backdrop_blur(px(12.0))
                .border_1()
                .border_color(rgba(0xffffff33))
                .shadow_lg()
                .items_center()
                .justify_center()
                .role(AccessibilityRole::Button)
                .label(move || crate::i18n::Tr(lang.get()).mobile_dock_expand())
                .on_press(move |_: &PressEvent| {
                    t_exp.mobile.mobile_toolbar_expanded.set(true);
                })
                .child(icon_view(Icon::ChevronUp, 19.0, rgb(0xf8fafc))),
        )
}

