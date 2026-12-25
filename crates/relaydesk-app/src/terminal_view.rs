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

pub const TERM_LINE_HEIGHT_PX: f32 = 16.0;
pub const TERM_CHAR_WIDTH_PX: f32 = 7.4;
pub const DEFAULT_TERM_COLS: u16 = 100;
/// 16 rows × 16px = 256px, fitting comfortably inside the 310px split panel even before
/// the first dynamic layout measurement triggers a resize.
pub const DEFAULT_TERM_ROWS: u16 = 16;
pub const FULL_TERM_ROWS: u16 = 34;
const SCROLLBACK_LINES: usize = 1000;

fn nz16(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).expect("non-zero u16")
}

/// Compute `(cols, rows)` that fit cleanly inside the visible terminal viewport without clipping
/// the bottom prompt row or right margin.
pub fn calc_grid_size(
    width_px: f32,
    height_px: f32,
    char_w_px: f32,
    line_h_px: f32,
) -> (u16, u16) {
    let cw = char_w_px.max(4.0);
    let lh = line_h_px.max(8.0);
    let cols = if width_px > cw {
        (width_px / cw).floor() as u16
    } else {
        DEFAULT_TERM_COLS
    }
    .clamp(20, 240);
    let rows = if height_px > lh {
        (height_px / lh).floor() as u16
    } else {
        DEFAULT_TERM_ROWS
    }
    .clamp(4, 120);
    (cols, rows)
}

/// VT100 parser callbacks that answer terminal device queries (DSR `ESC[6n`, `ESC[5n`,
/// DA1 `ESC[c`, DA2 `ESC[>c`) so Windows ConPTY, PowerShell PSReadLine, and interactive TUI apps
/// never stall waiting for cursor/capability reports.
#[derive(Default)]
struct TerminalParserCallbacks {
    pending_replies: Vec<Vec<u8>>,
    title: Option<String>,
}

impl vt100::Callbacks for TerminalParserCallbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        if let Ok(s) = std::str::from_utf8(title) {
            let trimmed = s.trim();
            self.title = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i2.is_some() {
            return;
        }
        let p0 = params
            .first()
            .and_then(|sub| sub.first())
            .copied()
            .unwrap_or(0);
        match (i1, c, p0) {
            // DSR: Cursor Position Report (CSI 6 n) -> CSI row ; col R (1-based)
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                let reply = format!("\x1b[{};{}R", row.saturating_add(1), col.saturating_add(1));
                self.pending_replies.push(reply.into_bytes());
            }
            // DSR: Device Status Report (CSI 5 n) -> CSI 0 n (Terminal OK)
            (None, 'n', 5) => {
                self.pending_replies.push(b"\x1b[0n".to_vec());
            }
            // DA1: Primary Device Attributes (CSI c / CSI 0 c) -> VT100 with AVO
            (None, 'c', 0) => {
                self.pending_replies.push(b"\x1b[?1;2c".to_vec());
            }
            // DA2: Secondary Device Attributes (CSI > c / CSI > 0 c)
            (Some(b'>'), 'c', 0) => {
                self.pending_replies.push(b"\x1b[>0;10;1c".to_vec());
            }
            _ => {}
        }
    }
}

/// Normalize clipboard text for PTY input (CRLF/LF -> CR) and wrap in bracketed-paste
/// sequences when requested by the remote shell/TUI.
pub fn encode_paste(text: &str, bracketed_paste: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed_paste {
        let mut out = Vec::with_capacity(normalized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(normalized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

/// Translate a GPUI `KeyDownEvent` into PTY stdin bytes (supporting Ctrl+keys,
/// arrow/navigation/F1-F12 keys, Windows Alt+<key>, AltGr, and UTF-8 characters).
pub fn encode_key_event(ev: &KeyDownEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let key = ev.keystroke.key.as_str();
    let mods = ev.keystroke.modifiers;

    // AltGr on Windows/Linux sets both control and alt and produces the composed key_char.
    if mods.control && mods.alt && !mods.platform {
        if let Some(ch) = &ev.keystroke.key_char {
            if !ch.is_empty() {
                return Some(ch.as_bytes().to_vec());
            }
        }
    }

    if mods.control && !mods.alt && !mods.platform {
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
            "6" | "^" => return Some(vec![0x1e]),
            "-" | "_" => return Some(vec![0x1f]),
            "space" | "2" | "@" => return Some(vec![0x00]),
            "backspace" => return Some(vec![0x08]),
            "up" => {
                return Some(if mods.shift {
                    b"\x1b[1;6A".to_vec()
                } else {
                    b"\x1b[1;5A".to_vec()
                });
            }
            "down" => {
                return Some(if mods.shift {
                    b"\x1b[1;6B".to_vec()
                } else {
                    b"\x1b[1;5B".to_vec()
                });
            }
            "right" => {
                return Some(if mods.shift {
                    b"\x1b[1;6C".to_vec()
                } else {
                    b"\x1b[1;5C".to_vec()
                });
            }
            "left" => {
                return Some(if mods.shift {
                    b"\x1b[1;6D".to_vec()
                } else {
                    b"\x1b[1;5D".to_vec()
                });
            }
            "home" => return Some(b"\x1b[1;5H".to_vec()),
            "end" => return Some(b"\x1b[1;5F".to_vec()),
            "delete" => return Some(b"\x1b[3;5~".to_vec()),
            _ => {}
        }
    }

    let xterm_mod = match (mods.shift, mods.alt, mods.control) {
        (true, false, false) => Some(b'2'),
        (false, true, false) => Some(b'3'),
        (true, true, false) => Some(b'4'),
        _ => None,
    };
    if let Some(m) = xterm_mod {
        let dir = match key {
            "up" => Some(b'A'),
            "down" => Some(b'B'),
            "right" => Some(b'C'),
            "left" => Some(b'D'),
            "home" => Some(b'H'),
            "end" => Some(b'F'),
            _ => None,
        };
        if let Some(code) = dir {
            return Some(vec![0x1b, b'[', b'1', b';', m, code]);
        }
    }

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
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(seq) = bytes {
        return Some(seq.to_vec());
    }

    if !mods.control && !mods.platform {
        if let Some(ch) = &ev.keystroke.key_char {
            if !ch.is_empty() {
                if mods.alt {
                    let mut out = vec![0x1b];
                    out.extend_from_slice(ch.as_bytes());
                    return Some(out);
                }
                return Some(ch.as_bytes().to_vec());
            }
        }
        // On Windows, ToUnicode returns 0 when Alt is held (`key_char` is None), while
        // `keystroke.key` still carries the single ASCII letter/symbol.
        if mods.alt && key.len() == 1 {
            let mut b = key.as_bytes()[0];
            if b.is_ascii_graphic() {
                if mods.shift && b.is_ascii_lowercase() {
                    b = b.to_ascii_uppercase();
                }
                return Some(vec![0x1b, b]);
            }
        }
    }
    None
}

/// Interactive VT100/ANSI remote terminal state owned by `RemoteViewerView`.
pub struct RemoteTerminalState {
    pub id: u32,
    pub open: bool,
    pub full_mode: bool,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_offset: usize,
    pub has_received_output: bool,
    pub closed_notice: Option<String>,
    pub focus_handle: FocusHandle,
    parser: vt100::Parser<TerminalParserCallbacks>,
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
            has_received_output: false,
            closed_notice: None,
            focus_handle,
            parser: vt100::Parser::new_with_callbacks(
                nz16(DEFAULT_TERM_ROWS),
                nz16(DEFAULT_TERM_COLS),
                SCROLLBACK_LINES,
                TerminalParserCallbacks::default(),
            ),
        }
    }

    pub fn open_or_reconnect(&mut self, handle: &ViewerHandle) {
        // Close any still-running remote PTY before opening a fresh session so hosts never leak shells.
        if self.open && self.closed_notice.is_none() {
            handle.close_terminal(self.id);
        }
        self.id = self.id.wrapping_add(1).max(1);
        self.open = true;
        self.closed_notice = None;
        self.has_received_output = false;
        self.scrollback_offset = 0;
        let rows = if self.full_mode {
            self.rows.max(FULL_TERM_ROWS)
        } else {
            self.rows.clamp(4, 120)
        };
        self.rows = rows;
        self.parser = vt100::Parser::new_with_callbacks(
            nz16(self.rows),
            nz16(self.cols),
            SCROLLBACK_LINES,
            TerminalParserCallbacks::default(),
        );
        handle.open_terminal(self.id, self.cols, self.rows);
    }

    pub fn close(&mut self, handle: &ViewerHandle) {
        if self.open {
            handle.close_terminal(self.id);
        }
        self.open = false;
        self.full_mode = false;
        self.has_received_output = false;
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
        self.resize_to(self.cols, next_rows, handle);
    }

    /// Resize both the local VT100 buffer and the remote PTY when viewport dimensions change.
    /// Returns `true` if dimensions actually changed.
    pub fn resize_to(&mut self, cols: u16, rows: u16, handle: &ViewerHandle) -> bool {
        let cols = cols.clamp(20, 240);
        let rows = rows.clamp(4, 120);
        if self.cols == cols && self.rows == rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        self.parser
            .screen_mut()
            .set_size(nz16(self.rows), nz16(self.cols));
        if self.open && self.closed_notice.is_none() {
            handle.terminal_resize(self.id, self.cols, self.rows);
        }
        true
    }

    /// Feed raw PTY output bytes into the VT100 parser and return any generated terminal
    /// query responses (such as DSR `ESC[r;cR` or DA1 `ESC[?1;2c`) that must be sent back.
    pub fn on_output(&mut self, id: u32, data: &[u8]) -> Vec<Vec<u8>> {
        if id != self.id {
            return Vec::new();
        }
        if !data.is_empty() {
            self.has_received_output = true;
        }
        self.scrollback_offset = 0;
        self.parser.screen_mut().set_scrollback(0);
        self.parser.process(data);
        std::mem::take(&mut self.parser.callbacks_mut().pending_replies)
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

    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    pub fn title(&self) -> Option<&str> {
        self.parser.callbacks().title.as_deref()
    }

    /// Normalize clipboard text for PTY input (CRLF/LF -> CR) and wrap in bracketed-paste
    /// sequences when requested by the remote shell/TUI.
    pub fn encode_paste_bytes(&self, text: &str) -> Vec<u8> {
        encode_paste(text, self.parser.screen().bracketed_paste())
    }

    /// Translate a GPUI `KeyDownEvent` into PTY stdin bytes (supporting Ctrl+keys,
    /// arrow/navigation/F1-F12 keys, Windows Alt+<key>, AltGr, and UTF-8 characters).
    pub fn key_event_to_bytes(&self, ev: &KeyDownEvent) -> Option<Vec<u8>> {
        encode_key_event(ev, self.parser.screen().application_cursor())
    }

    /// Build compact styled lines from the current VT100 screen buffer.
    pub fn render_screen_rows(&self, mono_font: SharedString) -> Vec<AnyElement> {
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
                    .line_height(px(TERM_LINE_HEIGHT_PX))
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
                    .h(px(TERM_LINE_HEIGHT_PX))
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
#[allow(clippy::too_many_arguments)]
pub fn render_terminal_header(
    language: UiLanguage,
    full_mode: bool,
    cols: u16,
    rows: u16,
    title: Option<&str>,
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
        None => match title {
            Some(t) => format!("{t} · {cols}×{rows}"),
            None => format!("{} · {cols}×{rows}", tr.pick("原生终端 (PTY)", "Native Terminal (PTY)")),
        },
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
                .overflow_hidden()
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

#[cfg(test)]
mod tests {
    use super::{
        SCROLLBACK_LINES, TerminalParserCallbacks, calc_grid_size, encode_key_event, encode_paste,
        nz16,
    };
    use gpui_kit::{KeyDownEvent, Keystroke, Modifiers};

    fn make_key_event(key: &str, key_char: Option<&str>, mods: Modifiers) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                modifiers: mods,
                key: key.to_string(),
                key_char: key_char.map(str::to_string),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    #[test]
    fn parser_callbacks_answer_conpty_and_psreadline_queries() {
        let mut parser = vt100::Parser::new_with_callbacks(
            nz16(24),
            nz16(80),
            SCROLLBACK_LINES,
            TerminalParserCallbacks::default(),
        );
        // Move cursor to 1-based row 5, col 12 and send DSR 6n, DSR 5n, DA1, DA2, and OSC title.
        parser.process(b"\x1b[5;12H\x1b[6n\x1b[5n\x1b[c\x1b[>0c\x1b]0;PowerShell\x07");

        let replies = std::mem::take(&mut parser.callbacks_mut().pending_replies);
        assert_eq!(
            replies,
            vec![
                b"\x1b[5;12R".to_vec(),
                b"\x1b[0n".to_vec(),
                b"\x1b[?1;2c".to_vec(),
                b"\x1b[>0;10;1c".to_vec(),
            ]
        );
        assert_eq!(parser.callbacks().title.as_deref(), Some("PowerShell"));
    }

    #[test]
    fn grid_size_calculation_fits_split_and_fullscreen_viewports() {
        // 310px split panel minus ~34px header & 12px vertical padding -> 264px height => 16 rows
        assert_eq!(calc_grid_size(800.0, 264.0, 7.4, 16.0), (108, 16));
        // Tiny bounds clamp safely to minimum usable terminal grid
        assert_eq!(calc_grid_size(50.0, 20.0, 7.4, 16.0), (20, 4));
    }

    #[test]
    fn paste_normalization_handles_crlf_and_bracketed_paste() {
        let mut parser = vt100::Parser::new_with_callbacks(
            nz16(16),
            nz16(80),
            SCROLLBACK_LINES,
            TerminalParserCallbacks::default(),
        );
        assert_eq!(
            encode_paste("dir\r\necho ok\n", parser.screen().bracketed_paste()),
            b"dir\recho ok\r"
        );

        parser.process(b"\x1b[?2004h");
        assert!(parser.screen().bracketed_paste());
        assert_eq!(
            encode_paste("echo hi\r\n", parser.screen().bracketed_paste()),
            b"\x1b[200~echo hi\r\x1b[201~"
        );
    }

    #[test]
    fn key_encoding_covers_ctrl_alt_windows_fallback_altgr_and_fn_keys() {
        assert_eq!(
            encode_key_event(&make_key_event("c", None, Modifiers::control()), false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key_event(&make_key_event("right", None, Modifiers::control()), false),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("up", None, Modifiers::default()), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("up", None, Modifiers::default()), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("f5", None, Modifiers::default()), false),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("enter", None, Modifiers::default()), false),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("backspace", None, Modifiers::default()), false),
            Some(b"\x7f".to_vec())
        );
        assert_eq!(
            encode_key_event(&make_key_event("tab", None, Modifiers::shift()), false),
            Some(b"\x1b[Z".to_vec())
        );
        // Windows Alt+f produces key_char = None
        assert_eq!(
            encode_key_event(&make_key_event("f", None, Modifiers::alt()), false),
            Some(b"\x1bf".to_vec())
        );
        // AltGr character (@ on German/EU keyboard)
        assert_eq!(
            encode_key_event(
                &make_key_event(
                    "q",
                    Some("@"),
                    Modifiers {
                        control: true,
                        alt: true,
                        ..Modifiers::default()
                    }
                ),
                false,
            ),
            Some(b"@".to_vec())
        );
        // Direct UTF-8 character
        assert_eq!(
            encode_key_event(&make_key_event("a", Some("中"), Modifiers::default()), false),
            Some("中".as_bytes().to_vec())
        );
    }
}
