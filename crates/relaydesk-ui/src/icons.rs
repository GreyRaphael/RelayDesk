use nsh_core::{element::ImageSrc, prelude::*};

/// Inline vector icons rendered via `nsh-core`'s SVG support (zero missing assets on any OS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Monitor,
    Terminal,
    Settings,
    Close,
    Wifi,
    Folder,
    File,
    Star,
    StarFilled,
    Trash,
    Keyboard,
    Mouse,
    ChevronUp,
    ChevronDown,
    MoreVertical,
    Grip,
    Clipboard,
    Check,
    Sliders,
    Maximize,
    Minimize,
    Copy,
    Eye,
    EyeOff,
    Edit,
    Refresh,
    Download,
    Upload,
    FolderPlus,
    ArrowUp,
    ChevronRight,
    HardDrive,
}

macro_rules! icon_svg {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#,
            $body,
            r#"</svg>"#
        )
    };
}

impl Icon {
    #[cfg(test)]
    pub const ALL: [Icon; 32] = [
        Icon::Monitor,
        Icon::Terminal,
        Icon::Settings,
        Icon::Close,
        Icon::Wifi,
        Icon::Folder,
        Icon::File,
        Icon::Star,
        Icon::StarFilled,
        Icon::Trash,
        Icon::Keyboard,
        Icon::Mouse,
        Icon::ChevronUp,
        Icon::ChevronDown,
        Icon::MoreVertical,
        Icon::Grip,
        Icon::Clipboard,
        Icon::Check,
        Icon::Sliders,
        Icon::Maximize,
        Icon::Minimize,
        Icon::Copy,
        Icon::Eye,
        Icon::EyeOff,
        Icon::Edit,
        Icon::Refresh,
        Icon::Download,
        Icon::Upload,
        Icon::FolderPlus,
        Icon::ArrowUp,
        Icon::ChevronRight,
        Icon::HardDrive,
    ];

    /// Static SVG markup using `currentColor` with no root `color` attribute so
    /// `nsh-core` caches each icon once and tints it via `.text_color(...)`.
    pub const fn markup(self) -> &'static str {
        match self {
            Icon::Monitor => icon_svg!(r#"<rect x="2" y="3" width="20" height="14" rx="2"/><path d="M8 21h8M12 17v4"/>"#),
            Icon::Terminal => icon_svg!(r#"<polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>"#),
            Icon::Settings => icon_svg!(r#"<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>"#),
            Icon::Close => icon_svg!(r#"<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>"#),
            Icon::Wifi => icon_svg!(r#"<path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/>"#),
            Icon::Folder => icon_svg!(r#"<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>"#),
            Icon::File => icon_svg!(r#"<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/>"#),
            Icon::Star => icon_svg!(r#"<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>"#),
            Icon::StarFilled => icon_svg!(r#"<polygon fill="currentColor" points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>"#),
            Icon::Trash => icon_svg!(r#"<polyline points="3 6 5 6 21 6"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6M14 11v6"/>"#),
            Icon::Keyboard => icon_svg!(r#"<rect x="2" y="5" width="20" height="14" rx="2"/><line x1="6" y1="9" x2="6.01" y2="9"/><line x1="10" y1="9" x2="10.01" y2="9"/><line x1="14" y1="9" x2="14.01" y2="9"/><line x1="18" y1="9" x2="18.01" y2="9"/><line x1="6" y1="13" x2="6.01" y2="13"/><line x1="10" y1="13" x2="10.01" y2="13"/><line x1="14" y1="13" x2="14.01" y2="13"/><line x1="18" y1="13" x2="18.01" y2="13"/><line x1="7" y1="16" x2="17" y2="16"/>"#),
            Icon::Mouse => icon_svg!(r#"<rect x="6" y="2" width="12" height="20" rx="6"/><line x1="12" y1="2" x2="12" y2="10"/><line x1="6" y1="10" x2="18" y2="10"/>"#),
            Icon::ChevronUp => icon_svg!(r#"<polyline points="18 15 12 9 6 15"/>"#),
            Icon::ChevronDown => icon_svg!(r#"<polyline points="6 9 12 15 18 9"/>"#),
            Icon::MoreVertical => icon_svg!(r#"<circle cx="12" cy="5" r="1.5" fill="currentColor"/><circle cx="12" cy="12" r="1.5" fill="currentColor"/><circle cx="12" cy="19" r="1.5" fill="currentColor"/>"#),
            Icon::Grip => icon_svg!(r#"<line x1="5" y1="7" x2="19" y2="7"/><line x1="3" y1="12" x2="21" y2="12"/><line x1="5" y1="17" x2="19" y2="17"/>"#),
            Icon::Clipboard => icon_svg!(r#"<path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/><rect x="8" y="2" width="8" height="4" rx="1"/>"#),
            Icon::Check => icon_svg!(r#"<polyline points="20 6 9 17 4 12"/>"#),
            Icon::Sliders => icon_svg!(r#"<line x1="4" y1="21" x2="4" y2="14"/><line x1="4" y1="10" x2="4" y2="3"/><line x1="12" y1="21" x2="12" y2="12"/><line x1="12" y1="8" x2="12" y2="3"/><line x1="20" y1="21" x2="20" y2="16"/><line x1="20" y1="12" x2="20" y2="3"/><line x1="1" y1="14" x2="7" y2="14"/><line x1="9" y1="8" x2="15" y2="8"/><line x1="17" y1="16" x2="23" y2="16"/>"#),
            Icon::Maximize => icon_svg!(r#"<polyline points="15 3 21 3 21 9"/><polyline points="9 21 3 21 3 15"/><line x1="21" y1="3" x2="14" y2="10"/><line x1="3" y1="21" x2="10" y2="14"/>"#),
            Icon::Minimize => icon_svg!(r#"<polyline points="4 14 10 14 10 20"/><polyline points="20 10 14 10 14 4"/><line x1="14" y1="10" x2="21" y2="3"/><line x1="3" y1="21" x2="10" y2="14"/>"#),
            Icon::Copy => icon_svg!(r#"<rect x="9" y="9" width="13" height="13" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>"#),
            Icon::Eye => icon_svg!(r#"<path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"/><circle cx="12" cy="12" r="3"/>"#),
            Icon::EyeOff => icon_svg!(r#"<path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19m-6.72-1.07a3 3 0 1 1-4.24-4.24"/><line x1="1" y1="1" x2="23" y2="23"/>"#),
            Icon::Edit => icon_svg!(r#"<path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z"/>"#),
            Icon::Refresh => icon_svg!(r#"<polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/>"#),
            Icon::Download => icon_svg!(r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/>"#),
            Icon::Upload => icon_svg!(r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="17 8 12 3 7 8"/><line x1="12" y1="3" x2="12" y2="15"/>"#),
            Icon::FolderPlus => icon_svg!(r#"<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/><line x1="12" y1="11" x2="12" y2="17"/><line x1="9" y1="14" x2="15" y2="14"/>"#),
            Icon::ArrowUp => icon_svg!(r#"<line x1="12" y1="19" x2="12" y2="5"/><polyline points="5 12 12 5 19 12"/>"#),
            Icon::ChevronRight => icon_svg!(r#"<polyline points="9 18 15 12 9 6"/>"#),
            Icon::HardDrive => icon_svg!(r#"<line x1="22" y1="12" x2="2" y2="12"/><path d="M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/><line x1="6" y1="16" x2="6.01" y2="16"/><line x1="10" y1="16" x2="10.01" y2="16"/>"#),
        }
    }
}

/// Render an inline SVG icon sized to `size` points, tinted via `currentColor` inheritance.
pub fn icon_view(
    icon: Icon,
    size: f32,
    color: impl IntoReactive<AdaptiveColor>,
) -> impl IntoElement {
    svg(ImageSrc::svg_markup(icon.markup()))
        .size(px(size))
        .text_color(color)
}

/// Embedded 64x64 full-color PNG tray icon rendered from `assets/icon.svg`.
///
/// Desktop NSH backends (`nsh-platform-windows` and `nsh-platform-linux`) treat
/// any SVG passed to `tray().icon(...)` as a monochrome template (`Natural::Vector`)
/// and replace all opaque pixels with solid white/black, turning the full-bleed
/// `assets/icon.svg` into a blank square. Passing a raster PNG keeps `template = false`
/// and preserves the full-color brand icon on both light and dark taskbars/panels.
const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");

fn encode_png_data_uri(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(22 + bytes.len().div_ceil(3) * 4);
    out.push_str("data:image/png;base64,");
    let (chunks, remainder) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(ALPHABET[(n & 0x3f) as usize] as char);
    }
    match remainder {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Full-color desktop tray icon source (data URI PNG).
pub fn tray_icon() -> ImageSrc {
    ImageSrc::from(encode_png_data_uri(TRAY_ICON_PNG))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_decodes_as_raster_png_not_vector_template() {
        let uri = encode_png_data_uri(TRAY_ICON_PNG);
        let (mime, bytes) =
            nsh_core::image::decode_data_uri(&uri).expect("tray icon data URI decodes");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, TRAY_ICON_PNG);
        assert_eq!(
            nsh_core::image::Natural::of(&bytes),
            Some(nsh_core::image::Natural::Pixels(64, 64))
        );
    }

    #[test]
    fn all_icons_use_static_current_color_markup_without_root_color() {
        for icon in Icon::ALL {
            let markup = icon.markup();
            assert!(
                markup.contains("currentColor"),
                "{icon:?} markup must inherit currentColor"
            );
            assert!(
                !markup.contains('#'),
                "{icon:?} markup must not embed literal hex colors: {markup}"
            );
            assert!(
                !markup.contains(" color="),
                "{icon:?} markup must not set a root color= attribute: {markup}"
            );
        }

        #[component]
        fn AllIcons() -> impl IntoElement {
            view()
                .children(Icon::ALL.into_iter().map(|icon| icon_view(icon, 16.0, rgb(0x2563eb))))
                .child(text("icons-ok"))
        }

        let cfg = nsh_engine::EngineConfig::new(nsh_engine::Root::of::<AllIcons>());
        let mut app = nsh_testing::Headless::start(cfg).expect("headless engine starts");
        app.wait_for("icons-ok")
            .expect("all 26 static currentColor SVG icons render");
    }
}
