use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{WEIGHT_HEADING, WEIGHT_REGULAR, toolbar_btn};
use nsh_base::TerminalEvent;
use nsh_core::prelude::*;
use std::cell::Cell;
use std::rc::Rc;

pub(super) fn terminal_panel(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let lang = st.language;
    let app_owner = st.app_owner;
    let standalone = tab.mode == relaydesk_proto::SessionMode::Terminal;
    let mode_sig = tab.term.terminal_mode;
    let t_hdr = tab.clone();
    let t_data = tab.clone();
    let t_resize = tab.clone();
    let t_flush = tab.clone();
    let t_quick = tab.clone();

    // Wait for `nsh_base::terminal()` to mount & bind `term_ref`, then replay any buffered
    // shell output (initial banner/prompt or history across close/reopen) and focus input.
    // Tie the retry loop to `Owner::current()` with a mount flag so rapid close/reopen cancels
    // stale loops before they can call `reset()` on a fresh terminal.
    let term_mounted = Rc::new(Cell::new(true));
    let tm_clean = Rc::clone(&term_mounted);
    cleanup(move || tm_clean.set(false));
    let tm_task = Rc::clone(&term_mounted);
    Owner::current().run(|| {
        spawn(async move {
            for _ in 0..30 {
                if !tm_task.get() || t_flush.closing.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                if t_flush.hydrate_mounted_terminal() {
                    if tm_task.get() {
                        t_flush.focus_terminal();
                    }
                    break;
                }
                next_frame().await;
            }
        });
    });

    // Explicit dark terminal palette so text NEVER falls back to Light Mode's dark foreground
    // (`#09090b`) on our fixed dark `#0b0f17` terminal canvas!
    let mut dark_term_palette = nsh_base::TerminalPalette::default();
    dark_term_palette.foreground = Some(rgb(0xe2e8f0).into());
    dark_term_palette.background = Some(rgb(0x0b0f17).into());

    // Reactive height + flex_grow keep `nsh_base::terminal()` mounted across Split <-> Full!
    view()
        .w_full()
        .min_h(px(0.0))
        .overflow_hidden()
        .flex_grow(move || {
            if mode_sig.get() == TerminalMode::Full {
                1.0_f32
            } else {
                0.0_f32
            }
        })
        .h(move || {
            if mode_sig.get() == TerminalMode::Full {
                auto()
            } else {
                px(300.0).into()
            }
        })
        .bg(rgb(0x0b0f17))
        .when(!standalone, |v| v.border_t_1().border_color(rgb(0x263244)))
        // Terminal header updates independently without touching the Terminal widget below
        .child(dynamic(move || {
            let tr = crate::i18n::Tr(lang.get());
            let full = mode_sig.get() == TerminalMode::Full;
            let exit_msg = t_hdr.term.term_exit_msg.get();
            let t_restart = t_hdr.clone();
            let t_full = t_hdr.clone();
            let t_close = t_hdr.clone();
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(10.0))
                .when(mobile && !standalone, |v| {
                    v.pt_safe_area_plus(px(6.0)).pb(px(6.0))
                })
                .when(!mobile || standalone, |v| v.py(px(5.0)))
                .bg(rgb(0x111827))
                .border_b_1()
                .border_color(rgb(0x263244))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon_view(Icon::Terminal, 14.0, rgb(0x60a5fa)))
                        .child(
                            text(tr.terminal_title())
                                .text_size(px(12.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(rgb(0xf8fafc)),
                        )
                        .children(exit_msg.map(|m| {
                            text(m).text_size(px(11.5)).text_color(rgb(0xfbbf24))
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(toolbar_btn(tr.terminal_restart(), false, false, move || {
                            let c = t_restart.term.term_cols.get_untracked();
                            let r = t_restart.term.term_rows.get_untracked();
                            t_restart.open_or_restart_terminal(c, r);
                            t_restart.focus_terminal();
                        }))
                        .children((!mobile && !standalone).then(|| {
                            toolbar_btn(tr.terminal_full(full), full, false, move || {
                                let next = if full {
                                    TerminalMode::Split
                                } else {
                                    TerminalMode::Full
                                };
                                t_full.set_terminal_mode(next);
                            })
                        }))
                        .children((!standalone).then(|| {
                            toolbar_btn(tr.close(), false, false, move || {
                                if mobile {
                                    dismiss_keyboard();
                                }
                                t_close.set_terminal_mode(TerminalMode::Closed);
                            })
                        })),
                )
        }))
        // Built-in NSH cross-platform Terminal (mounted ONCE for the terminal session lifetime!)
        .child(
            nsh_base::terminal()
                .component_ref(&tab.term.term_ref)
                .palette(dark_term_palette)
                .send_composing(mobile)
                .flex_1()
                .min_h(px(0.0))
                .px(px(8.0))
                .py(px(6.0))
                .font_size(px(13.0))
                .line_height(px(18.0))
                .on_data(move |data: &SharedString| {
                    let tid = t_data.term.term_id.get_untracked();
                    if tid > 0 {
                        t_data
                            .handle
                            .terminal_input(tid, data.as_bytes().to_vec());
                    }
                })
                .on_resize(move |ev: &TerminalEvent| {
                    if let TerminalEvent::Resize(cols, rows) = *ev {
                        let c = cols.clamp(20, 400) as u16;
                        let r = rows.clamp(6, 200) as u16;
                        t_resize.term.term_cols.set(c);
                        t_resize.term.term_rows.set(r);
                        let tid = t_resize.term.term_id.get_untracked();
                        if tid > 0 && t_resize.term.term_open_sent.get_untracked() {
                            t_resize.handle.terminal_resize(tid, c, r);
                        }
                    }
                }),
        )
        // Mobile-only Terminal Quick-Key Strip (sits right above Android soft keyboard or bottom safe area)
        .children(mobile.then(move || {
            let keys: [(&'static str, &'static [u8], bool); 13] = [
                ("↵", b"\r", true),
                ("Esc", b"\x1b", false),
                ("Tab", b"\t", false),
                ("Ctrl+C", b"\x03", true),
                ("Ctrl+D", b"\x04", true),
                ("Ctrl+L", b"\x0c", false),
                ("↑", b"\x1b[A", false),
                ("↓", b"\x1b[B", false),
                ("←", b"\x1b[D", false),
                ("→", b"\x1b[C", false),
                ("|", b"|", false),
                ("/", b"/", false),
                ("~", b"~", false),
            ];
            let t_kb = t_quick.clone();
            let t_paste = t_quick.clone();
            view()
                .w_full()
                .bg(rgb(0x0f172a))
                .border_t_1()
                .border_color(rgb(0x263244))
                .pb(move || {
                    let kh = keyboard_height().0;
                    if kh > 1.0 {
                        px(kh)
                    } else {
                        safe_area().bottom
                    }
                })
                .child(
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .px(px(8.0))
                        .py(px(6.0))
                        .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            // Explicit Keyboard focus button so Android soft keyboard can always be summoned
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0x2563ebcc))
                                    .active(|s| s.opacity(0.75))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        t_kb.focus_terminal();
                                    })
                                    .child(icon_view(Icon::Keyboard, 13.5, rgb(0xffffff)))
                                    .child(
                                        text(move || {
                                            crate::i18n::Tr(lang.get()).pick("键盘", "Keys")
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xffffff)),
                                    ),
                            )
                            .children(keys.into_iter().map(move |(label, bytes, clear_ime)| {
                                let t_k = t_quick.clone();
                                view()
                                    .h(px(30.0))
                                    .min_w(px(34.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff18))
                                    .border_1()
                                    .border_color(rgba(0xffffff18))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(rgb(0x2563eb)))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        let tid = t_k.term.term_id.get_untracked();
                                        if tid > 0 {
                                            t_k.handle.terminal_input(tid, bytes.to_vec());
                                            if clear_ime {
                                                t_k.clear_terminal_input();
                                            }
                                        }
                                    })
                                    .child(
                                        text(label)
                                            .text_size(px(12.0))
                                            .font_weight(WEIGHT_REGULAR)
                                            .text_color(rgb(0xf8fafc)),
                                    )
                            }))
                            .child(
                                view()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff18))
                                    .border_1()
                                    .border_color(rgba(0xffffff18))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(rgb(0x2563eb)))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        let t = t_paste.clone();
                                        app_owner.run(|| {
                                            spawn(async move {
                                                let tid = t.term.term_id.get_untracked();
                                                if tid > 0 {
                                                    let txt = clipboard_text().await;
                                                    if !txt.is_empty() {
                                                        t.handle.terminal_input(
                                                            tid,
                                                            txt.into_bytes(),
                                                        );
                                                    }
                                                }
                                            });
                                        });
                                    })
                                    .child(
                                        text(move || {
                                            crate::i18n::Tr(lang.get()).pick("粘贴", "Paste")
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xf8fafc)),
                                    ),
                            ),
                    ),
                )
        }))
}
