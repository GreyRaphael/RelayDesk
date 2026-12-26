fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-changed=relaydesk-app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // Embed `assets/icon.ico` as PE resource ID 1, which Windows Explorer,
        // shortcuts, and `nsh-platform-windows` (`register_classes`,
        // `has_own_icon`, `tray::app_icon`) all load automatically.
        let result = embed_resource::compile("relaydesk-app.rc", embed_resource::NONE);
        if cfg!(windows) {
            result.manifest_required().unwrap();
        } else {
            result.manifest_optional().unwrap();
        }
    }
}
