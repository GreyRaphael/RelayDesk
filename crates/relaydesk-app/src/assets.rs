use gpui_kit::{
    AssetSource, Result, SharedString,
    assets::{Assets as DefaultComponentAssets, icon_assets},
};
use std::borrow::Cow;

// Embed only the Lucide icons actually used by RelayDesk (in addition to gpui-component's
// default widget bundle `Assets`), keeping the release binary compact while guaranteeing
// every icon renders cleanly on Windows, Linux, and macOS.
icon_assets!(
    AppIconAssets,
    [
        Activity,
        ArrowLeftRight,
        ArrowUp,
        Check,
        ChevronDown,
        ChevronRight,
        ChevronUp,
        CircleAlert,
        Copy,
        Cpu,
        Download,
        Expand,
        EyeOff,
        File,
        Folder,
        FolderPlus,
        FolderUp,
        Gauge,
        Globe,
        Info,
        Keyboard,
        Languages,
        Laptop,
        Lock,
        LogIn,
        LogOut,
        Maximize2,
        Minimize2,
        Monitor,
        MonitorCheck,
        MonitorCloud,
        MonitorOff,
        Moon,
        Network,
        PanelBottom,
        Pencil,
        Plug,
        Radar,
        RefreshCw,
        Search,
        Server,
        Settings,
        Shield,
        ShieldCheck,
        Shrink,
        Star,
        StarFill,
        Sun,
        Terminal,
        Trash,
        Unplug,
        Upload,
        User,
        Wifi,
        X,
    ]
);

/// Composite asset source serving RelayDesk's own Lucide icons first and falling back to
/// `gpui-component`'s default widget icon bundle.
#[derive(Clone, Copy, Debug, Default)]
pub struct RelayDeskAssets;

impl AssetSource for RelayDeskAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(data) = AppIconAssets.load(path)? {
            return Ok(Some(data));
        }
        DefaultComponentAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = AppIconAssets.list(path)?;
        for extra in DefaultComponentAssets.list(path)? {
            if !items.contains(&extra) {
                items.push(extra);
            }
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::RelayDeskAssets;
    use gpui_kit::{AssetSource, assets::IconName};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    /// Guard against missing-icon regressions: scan every `.rs` source file in `relaydesk-app`
    /// for `IconName::<Variant>` and verify every single referenced icon loads non-empty SVG bytes.
    #[test]
    fn all_referenced_icons_are_bundled() {
        let mut by_variant: BTreeMap<String, IconName> = BTreeMap::new();
        for &icon in IconName::ALL {
            by_variant.insert(format!("{icon:?}"), icon);
        }

        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for entry in fs::read_dir(&src_dir).expect("read relaydesk-app/src") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&path).expect("read source file");
            let mut rest = content.as_str();
            while let Some(pos) = rest.find("IconName::") {
                let after = &rest[pos + "IconName::".len()..];
                let ident_len = after
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                if ident_len > 0 {
                    let ident = &after[..ident_len];
                    if ident != "ALL" && ident != "path" {
                        referenced.insert(ident.to_string());
                    }
                }
                rest = &after[ident_len..];
            }
        }

        assert!(
            !referenced.is_empty(),
            "expected IconName references in relaydesk-app/src"
        );

        let mut missing = Vec::new();
        for variant in &referenced {
            let Some(&icon) = by_variant.get(variant) else {
                missing.push(format!("{variant} (unknown IconName variant)"));
                continue;
            };
            let path = icon.path();
            match RelayDeskAssets.load(path.as_ref()) {
                Ok(Some(bytes)) if !bytes.is_empty() => {}
                Ok(_) => missing.push(format!("{variant} ({path}: empty/None)")),
                Err(e) => missing.push(format!("{variant} ({path}: {e})")),
            }
        }

        assert!(
            missing.is_empty(),
            "RelayDeskAssets is missing bundled icons referenced in UI: {missing:?}"
        );
    }
}
