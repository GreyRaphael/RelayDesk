use super::*;

pub(super) fn utf16_z_from_fixed(buf: &[u16]) -> Vec<u16> {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(len + 1);
    out.extend_from_slice(&buf[..len]);
    out.push(0);
    out
}

pub(super) fn pcwstr_or_null(name: &[u16]) -> PCWSTR {
    if name.len() <= 1 {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(name.as_ptr())
    }
}

pub(super) fn find_primary_display_device_name() -> Vec<u16> {
    let mut attached_fallback = Vec::new();
    let mut any_fallback = Vec::new();
    unsafe {
        for idx in 0u32..16 {
            let mut dd = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                break;
            }
            let dev = utf16_z_from_fixed(&dd.DeviceName);
            if dev.is_empty() {
                continue;
            }
            let flags = dd.StateFlags.0;
            if (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0 {
                return dev;
            }
            if attached_fallback.is_empty() && (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) != 0
            {
                attached_fallback = dev;
            } else if any_fallback.is_empty() {
                any_fallback = dev;
            }
        }
    }
    if !attached_fallback.is_empty() {
        attached_fallback
    } else {
        any_fallback
    }
}

fn describe_disp_change(code: DISP_CHANGE) -> &'static str {
    match code {
        DISP_CHANGE_SUCCESSFUL => "DISP_CHANGE_SUCCESSFUL",
        DISP_CHANGE_RESTART => "DISP_CHANGE_RESTART (restart required)",
        DISP_CHANGE_FAILED => "DISP_CHANGE_FAILED (display driver failed)",
        DISP_CHANGE_BADMODE => "DISP_CHANGE_BADMODE (resolution not supported by driver)",
        DISP_CHANGE_NOTUPDATED => "DISP_CHANGE_NOTUPDATED",
        DISP_CHANGE_BADFLAGS => "DISP_CHANGE_BADFLAGS",
        DISP_CHANGE_BADPARAM => "DISP_CHANGE_BADPARAM",
        DISP_CHANGE_BADDUALVIEW => "DISP_CHANGE_BADDUALVIEW",
        _ => "DISP_CHANGE_UNKNOWN",
    }
}

unsafe fn cds_test_mode(
    dev: PCWSTR,
    width: u32,
    height: u32,
    bpp: u32,
    freq: u32,
    allow_null_fallback: bool,
) -> bool {
    let bits = if bpp == 0 { 32 } else { bpp };
    if freq > 0 {
        let dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmBitsPerPel: bits,
            dmPelsWidth: width,
            dmPelsHeight: height,
            dmDisplayFrequency: freq,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY,
            ..Default::default()
        };
        if unsafe { ChangeDisplaySettingsExW(dev, Some(&dm), None, CDS_TEST, None) }
            == DISP_CHANGE_SUCCESSFUL
        {
            return true;
        }
    }
    // Retry with a clean DEVMODEW omitting refresh rate (many headless/virtual drivers reject
    // an explicit refresh rate or stale driver fields from EDS_RAWMODE).
    let clean = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: bits,
        dmPelsWidth: width,
        dmPelsHeight: height,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    };
    if unsafe { ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_TEST, None) }
        == DISP_CHANGE_SUCCESSFUL
    {
        return true;
    }
    if allow_null_fallback && !dev.is_null() {
        return unsafe {
            ChangeDisplaySettingsExW(PCWSTR::null(), Some(&clean), None, CDS_TEST, None)
        } == DISP_CHANGE_SUCCESSFUL;
    }
    false
}

pub(super) fn enumerate_windows_display_modes(
    device_name: &[u16],
    cur_w: u32,
    cur_h: u32,
    is_headless: bool,
    allow_null_fallback: bool,
) -> Vec<DisplayResolution> {
    let dev = pcwstr_or_null(device_name);
    let mut modes_32: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut modes_any: BTreeSet<(u32, u32)> = BTreeSet::new();

    unsafe {
        for i in 0u32..2048 {
            let mut dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm).as_bool() {
                break;
            }
            if dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
                if dm.dmBitsPerPel == 32 || dm.dmBitsPerPel == 0 {
                    modes_32.insert((dm.dmPelsWidth, dm.dmPelsHeight));
                }
                if dm.dmBitsPerPel >= 16 || dm.dmBitsPerPel == 0 {
                    modes_any.insert((dm.dmPelsWidth, dm.dmPelsHeight));
                }
            }
        }
    }

    let mut set = if !modes_32.is_empty() {
        modes_32
    } else {
        modes_any
    };

    // On headless Win10 hosts (no physical EDID), Windows often hides higher graphics modes
    // from standard `EnumDisplaySettingsW`. Probe `EDS_RAWMODE` and standard desktop presets,
    // verifying each candidate via `CDS_TEST` so we only advertise modes the driver accepts.
    if is_headless || set.len() <= 1 {
        let probe_raw = |target_dev: PCWSTR, out: &mut BTreeSet<(u32, u32)>| unsafe {
            for i in 0u32..2048 {
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if !EnumDisplaySettingsExW(
                    target_dev,
                    ENUM_DISPLAY_SETTINGS_MODE(i),
                    &mut dm,
                    EDS_RAWMODE,
                )
                .as_bool()
                {
                    break;
                }
                let pair = (dm.dmPelsWidth, dm.dmPelsHeight);
                if pair.0 >= 800
                    && pair.1 >= 600
                    && pair.0 <= 3840
                    && pair.1 <= 2160
                    && (dm.dmBitsPerPel == 32 || dm.dmBitsPerPel == 0)
                    && !out.contains(&pair)
                    && cds_test_mode(
                        target_dev,
                        pair.0,
                        pair.1,
                        dm.dmBitsPerPel,
                        dm.dmDisplayFrequency,
                        allow_null_fallback,
                    )
                {
                    out.insert(pair);
                }
            }
        };
        probe_raw(dev, &mut set);
        if allow_null_fallback && !dev.is_null() && set.len() <= 1 {
            probe_raw(PCWSTR::null(), &mut set);
        }

        const STANDARD_PRESETS: &[(u32, u32)] = &[
            (2560, 1440),
            (1920, 1200),
            (1920, 1080),
            (1680, 1050),
            (1600, 900),
            (1440, 900),
            (1366, 768),
            (1280, 1024),
            (1280, 800),
            (1280, 720),
            (1024, 768),
            (800, 600),
        ];
        for &(pw, ph) in STANDARD_PRESETS {
            if set.contains(&(pw, ph)) {
                continue;
            }
            if unsafe { cds_test_mode(dev, pw, ph, 32, 0, allow_null_fallback) } {
                set.insert((pw, ph));
            }
        }
    }

    if cur_w > 0 && cur_h > 0 {
        set.insert((cur_w, cur_h));
    }

    let mut out: Vec<DisplayResolution> = set
        .into_iter()
        .map(|(width, height)| DisplayResolution { width, height })
        .collect();
    out.sort_by(|a, b| {
        let area_a = (a.width as u64) * (a.height as u64);
        let area_b = (b.width as u64) * (b.height as u64);
        area_b.cmp(&area_a).then_with(|| b.width.cmp(&a.width))
    });
    out
}

fn find_matching_devmode(device_name: &[u16], width: u32, height: u32) -> Option<DEVMODEW> {
    let dev = pcwstr_or_null(device_name);
    let mut best: Option<DEVMODEW> = None;

    for raw in [false, true] {
        unsafe {
            for i in 0u32..2048 {
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let ok = if raw {
                    EnumDisplaySettingsExW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm, EDS_RAWMODE)
                        .as_bool()
                } else {
                    EnumDisplaySettingsW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm).as_bool()
                };
                if !ok {
                    break;
                }
                if dm.dmPelsWidth != width || dm.dmPelsHeight != height {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some(prev) => {
                        (dm.dmBitsPerPel > prev.dmBitsPerPel)
                            || (dm.dmBitsPerPel == prev.dmBitsPerPel
                                && dm.dmDisplayFrequency > prev.dmDisplayFrequency)
                    }
                };
                if better {
                    best = Some(dm);
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best
}

pub(super) fn apply_windows_display_resolution(
    device_name: &[u16],
    width: u32,
    height: u32,
    allow_null_fallback: bool,
) -> Result<()> {
    if width < 640 || height < 480 {
        anyhow::bail!("resolution {width}x{height} is below minimum supported size (640x480)");
    }
    let dev = pcwstr_or_null(device_name);
    let mut dm = find_matching_devmode(device_name, width, height).unwrap_or_else(|| DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: 32,
        dmPelsWidth: width,
        dmPelsHeight: height,
        ..Default::default()
    });
    dm.dmSize = size_of::<DEVMODEW>() as u16;
    dm.dmPelsWidth = width;
    dm.dmPelsHeight = height;
    if dm.dmBitsPerPel == 0 {
        dm.dmBitsPerPel = 32;
    }
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    if dm.dmDisplayFrequency > 0 {
        dm.dmFields |= DM_DISPLAYFREQUENCY;
    }

    let clean = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: dm.dmBitsPerPel,
        dmPelsWidth: width,
        dmPelsHeight: height,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    };

    unsafe {
        let mut res = ChangeDisplaySettingsExW(dev, Some(&dm), None, CDS_TYPE(0), None);
        if res != DISP_CHANGE_SUCCESSFUL {
            // Some drivers reject an explicit refresh rate or stale EDS_RAWMODE fields;
            // retry with a clean width/height/bpp DEVMODEW.
            res = ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_TYPE(0), None);
        }
        if res != DISP_CHANGE_SUCCESSFUL {
            res = ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_UPDATEREGISTRY, None);
        }
        if res != DISP_CHANGE_SUCCESSFUL && allow_null_fallback && !dev.is_null() {
            let fallback = ChangeDisplaySettingsW(Some(&clean), CDS_TYPE(0));
            if fallback == DISP_CHANGE_SUCCESSFUL {
                res = fallback;
            }
        }
        if res != DISP_CHANGE_SUCCESSFUL {
            anyhow::bail!(
                "failed to switch Windows display to {width}x{height}: {}",
                describe_disp_change(res)
            );
        }
    }
    Ok(())
}
