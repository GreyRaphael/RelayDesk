use crate::i18n::Tr;
use gpui_kit::{
    assets::IconName,
    base::StyledExt,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        label::Label,
    },
    *,
};
use relaydesk_core::{config::UiLanguage, viewer::ViewerHandle};
use std::num::NonZeroU16;

pub const DEFAULT_TERM_COLS: u16 = 110;
pub const DEFAULT_TERM_ROWS: u16 = 22;
pub const FULL_TERM_ROWS: u16 = 38;
const SCROLLBACK_LINES: usize = 1000;

fn nz16(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).expect("non-zero u16")
}

/// Interactive VT100/ANSI remote terminal state owned by `RemoteViewerView`.
pub struct RemoteTerminalState {
    pub id: u32,
    pub open: bool,
    pub full_mode: bool,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_offset: usize,
    pub closed_notice: Option<String>,
    pub focus_handle: FocusHandle,
    parser: vt100::Parser,
}

impl RemoteTerminalState {
    pub fn new(focus_handle: FocusHandle) -> Self {
        Self {
            id: 1,
            open: false,
            full_mode: false,
            cols: DEFAULT_TERM_COLS,
            rows: DEFAULT_TERM_ROWS,
            scrollback_offset: 0,
            closed_notice: None,
            focus_handle,
            parser: vt100::Parser::new(
                nz16(DEFAULT_TERM_ROWS),
                nz16(DEFAULT_TERM_COLS),
                SCROLLBACK_LINES,
            ),
        }
    }

    pub fn open_or_reconnect(&mut self, handle: &ViewerHandle) {
        self.id = self.id.wrapping_add(1).max(1);
        self.open = true;
        self.closed_notice = None;
        self.scrollback_offset = 0;
        let rows = if self.full_mode {
            FULL_TERM_ROWS
        } else {
            DEFAULT_TERM_ROWS
        };
        self.rows = rows;
        self.parser = vt100::Parser::new(nz16(self.rows), nz16(self.cols), SCROLLBACK_LINES);
        handle.open_terminal(self.id, self.cols, self.rows);
    }

    pub fn close(&mut self, handle: &ViewerHandle) {
        if self.open {
            handle.close_terminal(self.id);
        }
        self.open = false;
        self.full_mode = false;
        self.closed_notice = None;
    }

    pub fn set_full_mode(&mut self, full: bool, handle: &ViewerHandle) {
        if self.full_mode == full {
            return;
        }
        self.full_mode = full;
        let next_rows = if full {
            FULL_TERM_ROWS
        } else {
            DEFAULT_TERM_ROWS
        };
        self.rows = next_rows;
        self.parser
            .screen_mut()
            .set_size(nz16(self.rows), nz16(self.cols));
        if self.open {
            handle.terminal_resize(self.id, self.cols, self.rows);
        }
    }

    pub fn on_output(&mut self, id: u32, data: &[u8]) {
        if id != self.id {
            return;
        }
        self.scrollback_offset = 0;
        self.parser.screen_mut().set_scrollback(0);
        self.parser.process(data);
    }

    pub fn on_closed(&mut self, id: u32, exit_code: Option<i32>, error: Option<String>) {
        if id != self.id {
            return;
        }
        self.closed_notice = Some(match (error, exit_code) {
            (Some(err), _) => err,
            (None, Some(code)) => format!("exit {code}"),
            (None, None) => "closed".to_string(),
        });
    }

    pub fn scroll_lines(&mut self, delta_lines: i32) {
        let next = if delta_lines > 0 {
            self.scrollback_offset.saturating_add(delta_lines as usize)
        } else {
            self.scrollback_offset
                .saturating_sub(delta_lines.unsigned_abs() as usize)
        }
        .min(SCROLLBACK_LINES);
        self.parser.screen_mut().set_scrollback(next);
        self.scrollback_offset = self.parser.screen().scrollback();
    }

    pub fn visible_plain_text(&self) -> String {
        self.parser.screen().contents()
    }

    /// Translate a GPUI `KeyDownEvent` into PTY stdin bytes (supporting Ctrl+keys,
    /// arrow/navigation keys, and UTF-8 characters). Returns `None` for local-only shortcuts.
    pub fn key_event_to_bytes(&self, ev: &KeyDownEvent) -> Option<Vec<u8>> {
        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;

        if mods.control && !mods.alt {
            if key.len() == 1 {
                let b = key.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    return Some(vec![b - b'a' + 1]);
                }
            }
            match key {
                "[" | "escape" => return Some(vec![0x1b]),
                "\\" => return Some(vec![0x1c]),
                "]" => return Some(vec![0x1d]),
                "space" => return Some(vec![0x00]),
                _ => {}
            }
        }

        let app_cursor = self.parser.screen().application_cursor();
        let bytes: Option<&[u8]> = match key {
            "enter" => Some(b"\r"),
            "backspace" => Some(b"\x7f"),
            "tab" => Some(if mods.shift { b"\x1b[Z" } else { b"\t" }),
            "escape" => Some(b"\x1b"),
            "space" => Some(b" "),
            "up" => Some(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
            "down" => Some(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
            "right" => Some(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }),
            "left" => Some(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }),
            "home" => Some(b"\x1b[H"),
            "end" => Some(b"\x1b[F"),
            "delete" => Some(b"\x1b[3~"),
            "insert" => Some(b"\x1b[2~"),
            "pageup" => Some(b"\x1b[5~"),
            "pagedown" => Some(b"\x1b[6~"),
            _ => None,
        };
        if let Some(seq) = bytes {
            return Some(seq.to_vec());
        }

        if let Some(ch) = &ev.keystroke.key_char {
            if !ch.is_empty() && !mods.control && !mods.platform {
                if mods.alt {
                    let mut out = vec![0x1b];
                    out.extend_from_slice(ch.as_bytes());
                    return Some(out);
                }
                return Some(ch.as_bytes().to_vec());
            }
        }
        None
    }

    /// Build compact styled lines from the current VT100 screen buffer.
    pub fn render_screen_rows(
        &self,
        mono_font: SharedString,
    ) -> Vec<AnyElement> {
        let screen = self.parser.screen();
        let (rows_nz, cols_nz) = screen.size();
        let rows = rows_nz.get();
        let cols = cols_nz.get();
        let (cur_row, cur_col) = screen.cursor_position();
        let show_cursor = !screen.hide_cursor() && self.scrollback_offset == 0;

        let mut elements = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            let mut spans: Vec<AnyElement> = Vec::new();
            let mut run_text = String::new();
            let mut run_fg = rgb(0xe5e7eb);
            let mut run_bg: Option<Rgba> = None;
            let mut run_bold = false;

            let flush_run = |spans: &mut Vec<AnyElement>,
                             text: &mut String,
                             fg: Rgba,
                             bg: Option<Rgba>,
                             bold: bool,
                             font: &SharedString| {
                if text.is_empty() {
                    return;
                }
                let content = std::mem::take(text);
                let mut el = div()
                    .font_family(font.clone())
                    .text_xs()
                    .line_height(px(16.0))
                    .whitespace_nowrap()
                    .text_color(fg);
                if let Some(bg_c) = bg {
                    el = el.bg(bg_c);
                }
                if bold {
                    el = el.font_semibold();
                }
                spans.push(el.child(content).into_any_element());
            };

            let mut c = 0u16;
            while c < cols {
                let Some(cell) = screen.cell(r, c) else {
                    c += 1;
                    continue;
                };
                if cell.is_wide_continuation() {
                    c += 1;
                    continue;
                }
                let is_cursor = show_cursor && r == cur_row && c == cur_col;
                let inverse = cell.inverse() ^ is_cursor;
                let base_fg = vt_color_to_rgba(cell.fgcolor(), true);
                let base_bg = vt_color_to_rgba(cell.bgcolor(), false);
                let (fg, bg) = if inverse {
                    (
                        base_bg.unwrap_or(rgb(0x0f1218)),
                        Some(base_fg.unwrap_or(rgb(0xe5e7eb))),
                    )
                } else {
                    (base_fg.unwrap_or(rgb(0xe5e7eb)), base_bg)
                };
                let bold = cell.bold();
                let ch = if cell.has_contents() {
                    cell.contents()
                } else {
                    " "
                };

                if !run_text.is_empty() && (fg != run_fg || bg != run_bg || bold != run_bold) {
                    flush_run(&mut spans, &mut run_text, run_fg, run_bg, run_bold, &mono_font);
                }
                if run_text.is_empty() {
                    run_fg = fg;
                    run_bg = bg;
                    run_bold = bold;
                }
                run_text.push_str(ch);
                c += 1;
            }
            flush_run(&mut spans, &mut run_text, run_fg, run_bg, run_bold, &mono_font);

            elements.push(
                div()
                    .flex()
                    .flex_row()
                    .h(px(16.0))
                    .children(spans)
                    .into_any_element(),
            );
        }
        elements
    }
}

fn vt_color_to_rgba(color: vt100::Color, is_fg: bool) -> Option<Rgba> {
    match color {
        vt100::Color::Default => None,
        vt100::Color::Idx(idx) => Some(ansi_256_to_rgba(idx)),
        vt100::Color::Rgb(r, g, b) => {
            let hex = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            let _ = is_fg;
            Some(rgb(hex))
        }
    }
}

fn ansi_256_to_rgba(idx: u8) -> Rgba {
    const ANSI16: [u32; 16] = [
        0x1e222a, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdce0e8,
        0x5c6370, 0xf7768e, 0x9ece6a, 0xf2cc8f, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xffffff,
    ];
    if idx < 16 {
        return rgb(ANSI16[idx as usize]);
    }
    if idx < 232 {
        let v = idx - 16;
        let r = (v / 36) * 51;
        let g = ((v % 36) / 6) * 51;
        let b = (v % 6) * 51;
        return rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32));
    }
    let gray = 8 + (idx - 232) * 10;
    let g = gray as u32;
    rgb((g << 16) | (g << 8) | g)
}

/// Render the sleek dark header bar shared by split and full-screen terminal views.
pub fn render_terminal_header(
    language: UiLanguage,
    full_mode: bool,
    closed_notice: Option<&str>,
    on_paste: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_copy: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_reconnect: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_toggle_full: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let tr = Tr(language);
    let theme = cx.theme();
    let status_dot = if closed_notice.is_some() {
        theme.warning
    } else {
        theme.success
    };
    let status_text = match closed_notice {
        Some(reason) => format!("{} ({reason})", tr.pick("已退出", "Exited")),
        None => tr.pick("原生终端 (PTY)", "Native Terminal (PTY)").to_string(),
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px_3()
        .py_1()
        .bg(rgb(0x161b24))
        .border_b_1()
        .border_color(rgb(0x272e3b))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(Icon::new(IconName::Terminal).xsmall().text_color(theme.primary))
                .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(status_dot))
                .child(
                    Label::new(status_text)
                        .text_xs()
                        .font_medium()
                        .text_color(rgb(0xe5e7eb)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    Button::new("btn-term-paste")
                        .ghost()
                        .xsmall()
                        .label(tr.pick("粘贴", "Paste"))
                        .on_click(on_paste),
                )
                .child(
                    Button::new("btn-term-copy")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label(tr.copy())
                        .on_click(on_copy),
                )
                .children(closed_notice.is_some().then(|| {
                    Button::new("btn-term-reconnect")
                        .primary()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .label(tr.pick("重开", "Restart"))
                        .on_click(on_reconnect)
                }))
                .child(
                    Button::new("btn-term-full")
                        .ghost()
                        .xsmall()
                        .compact()
                        .icon(if full_mode {
                            IconName::PanelBottom
                        } else {
                            IconName::Maximize2
                        })
                        .tooltip(if full_mode {
                            tr.pick("切回分屏（恢复桌面画面）", "Split view (resume video)")
                        } else {
                            tr.pick("全屏终端（暂停视频省流量）", "Full terminal (pause video)")
                        })
                        .on_click(on_toggle_full),
                )
                .child(
                    Button::new("btn-term-close")
                        .ghost()
                        .xsmall()
                        .compact()
                        .icon(IconName::X)
                        .on_click(on_close),
                ),
        )
}
