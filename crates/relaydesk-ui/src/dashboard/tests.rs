use super::*;

    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use relaydesk_core::{config::AppConfig, transport::lan::DiscoveredLanPeer};
    use std::sync::Mutex;

    #[derive(Default)]
    struct ConnectObs {
        session_keys: Vec<String>,
        remembered_pin: Option<String>,
    }

    static CONNECT_OBS: Mutex<ConnectObs> = Mutex::new(ConnectObs {
        session_keys: Vec::new(),
        remembered_pin: None,
    });
    static EDIT_OBS: Mutex<Option<String>> = Mutex::new(None);

    fn isolated_config_path(name: &str) -> std::path::PathBuf {
        crate::tests::reset_isolated_test_config_dir(name).join("config.json")
    }

    #[component]
    fn TestConnectLanDashboard() -> impl IntoElement {
        let st = AppState::init();
        st.set_config(AppConfig::default());
        st.lan_peers.set(vec![DiscoveredLanPeer {
            device_id: "peer-1".to_string(),
            name: "Office PC".to_string(),
            os: "linux".to_string(),
            ip: "127.0.0.1".to_string(),
            direct_port: 1,
            pin_configured: true,
        }]);
        let st_obs = st.clone();
        effect(move || {
            let keys: Vec<String> = st_obs
                .sessions
                .get()
                .into_iter()
                .map(|s| s.target_key)
                .collect();
            let remembered = st_obs
                .remembered_lan_pins
                .borrow()
                .get("lan:127.0.0.1:1")
                .cloned();
            if let Ok(mut g) = CONNECT_OBS.lock() {
                g.session_keys = keys;
                g.remembered_pin = remembered;
            }
        });
        let st_modal = st.clone();
        view()
            .flex_1()
            .relative()
            .child(devices_dashboard(st))
            .child(pin_prompt_modal(st_modal))
    }

    #[component]
    fn TestEditLocalPinHarness() -> impl IntoElement {
        let st = AppState::init();
        let cfg = AppConfig {
            direct_token: Some("111222".to_string()),
            ..Default::default()
        };
        st.set_config(cfg);
        let st_obs = st.clone();
        effect(move || {
            let pin = st_obs.get_config().direct_token;
            if let Ok(mut g) = EDIT_OBS.lock() {
                *g = pin;
            }
        });
        let ps_card = st.pin_prompt.clone();
        let hu_card = HostCardUiState::new();
        let st_card = st.clone();
        let st_modal = st.clone();
        view()
            .flex_1()
            .relative()
            .child(dynamic(move || {
                let pal = Palette::for_dark(st_card.dark_mode.get());
                host_hero_card(st_card.clone(), ps_card.clone(), hu_card.clone(), pal)
            }))
            .child(pin_prompt_modal(st_modal))
    }

    #[test]
    fn headless_connect_lan_pin_modal_validates_cancels_and_connects() {
        let _guard = crate::tests::test_config_lock();
        let _ = isolated_config_path("dashboard-connect-lan-pin");
        if let Ok(mut g) = CONNECT_OBS.lock() {
            *g = ConnectObs::default();
        }
        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<TestConnectLanDashboard>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless engine starts");

        app.wait_for("Office PC").expect("shows discovered LAN peer");
        app.press("Office PC").expect("opens LAN PIN modal");
        app.wait_for("输入 Office PC 的访问 PIN")
            .expect("shows cross-platform PIN modal title");
        app.wait_for("127.0.0.1:1").expect("shows peer address");

        // Escape while the PIN input is focused closes the modal cleanly.
        app.press_key("Escape").expect("presses Escape in focused PIN input");
        assert!(
            !app.screen()
                .texts().contains(&"输入 Office PC 的访问 PIN"),
            "Escape while PIN input is focused must close modal"
        );

        // Re-open and test empty submit validation.
        app.press("Office PC").expect("re-opens LAN PIN modal");
        app.wait_for("输入 Office PC 的访问 PIN")
            .expect("shows cross-platform PIN modal title");

        // Empty submit stays open with inline validation error.
        app.press("立即连接").expect("submits empty PIN");
        app.wait_for("请输入对方 PIN 码")
            .expect("shows inline validation error for empty PIN");
        app.wait_for("输入 Office PC 的访问 PIN")
            .expect("keeps modal open on validation error");

        // Typing clears validation error; Cancel closes without creating a session.
        app.type_text("输入对方 PIN 码", "998877")
            .expect("types LAN PIN");
        assert!(
            !app.screen().texts().contains(&"请输入对方 PIN 码"),
            "typing a PIN must clear inline validation error"
        );
        app.press("取消").expect("cancels PIN modal");
        assert!(
            !app.screen()
                .texts().contains(&"输入 Office PC 的访问 PIN"),
            "cancel must close modal"
        );
        assert!(
            CONNECT_OBS.lock().unwrap().session_keys.is_empty(),
            "cancel must not open a session"
        );

        // Re-open, enter PIN, submit -> creates LAN session and remembers PIN.
        app.press("Office PC").expect("re-opens LAN PIN modal");
        app.wait_for("输入 Office PC 的访问 PIN")
            .expect("modal re-opened");
        app.type_text("输入对方 PIN 码", "123456")
            .expect("types valid LAN PIN");
        app.press("立即连接").expect("submits LAN PIN");
        assert!(
            !app.screen()
                .texts().contains(&"输入 Office PC 的访问 PIN"),
            "submit must close modal"
        );
        let obs = CONNECT_OBS.lock().unwrap();
        assert_eq!(obs.session_keys, vec!["lan:127.0.0.1:1".to_string()]);
        assert_eq!(obs.remembered_pin.as_deref(), Some("123456"));
    }

    #[test]
    fn headless_edit_local_pin_modal_cancels_saves_and_clears() {
        let _guard = crate::tests::test_config_lock();
        let _ = isolated_config_path("dashboard-edit-local-pin");
        *EDIT_OBS.lock().unwrap() = None;
        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<TestEditLocalPinHarness>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless engine starts");

        app.wait_for("修改").expect("shows edit PIN button");

        // Cancel preserves existing PIN.
        app.press("修改").expect("opens edit PIN modal");
        app.wait_for("设置本机局域网 PIN 码")
            .expect("shows edit local PIN modal");
        app.type_text("留空则仅允许已登录账号访问", "000000")
            .expect("edits PIN input");
        app.press("取消").expect("cancels edit PIN modal");
        assert_eq!(EDIT_OBS.lock().unwrap().as_deref(), Some("111222"));

        // Save updates local PIN and persists to isolated config.
        app.press("修改").expect("re-opens edit PIN modal");
        app.wait_for("设置本机局域网 PIN 码")
            .expect("modal re-opened");
        app.type_text("留空则仅允许已登录账号访问", "654321")
            .expect("types new local PIN");
        app.press("保存设置").expect("saves local PIN");
        assert_eq!(EDIT_OBS.lock().unwrap().as_deref(), Some("654321"));

        // Blank submit clears local PIN (allowed per edit_pin_desc).
        app.press("修改").expect("opens edit PIN modal to clear");
        app.wait_for("设置本机局域网 PIN 码")
            .expect("modal re-opened");
        app.clear("留空则仅允许已登录账号访问")
            .expect("clears local PIN input");
        app.press("保存设置").expect("saves cleared local PIN");
        assert_eq!(*EDIT_OBS.lock().unwrap(), None);
    }

    #[test]
    fn headless_pin_prompt_covers_root_handles_escape_backdrop_and_dismisses() {
        let _guard = crate::tests::test_config_lock();
        let cfg_path = isolated_config_path("pin-modal-root");
        let mut init_cfg = AppConfig::default();
        init_cfg.record_connection(
            "lan:127.0.0.1:1".into(),
            "Lab PC".into(),
            "linux".into(),
            SavedDeviceKind::DirectLan {
                ip: "127.0.0.1".into(),
                port: 1,
                pin: String::new(),
            },
        );
        init_cfg.save(&cfg_path).expect("writes seeded config");

        let mut cfg = EngineConfig::new(nsh_engine::Root::of::<crate::RelayDeskApp>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("real RelayDeskApp starts");
        app.wait_for("Lab PC").expect("seeded saved device visible");

        // 1. Open PIN modal; Escape closes it even with input auto-focused.
        app.press("Lab PC").expect("opens PIN prompt");
        app.wait_for("输入 Lab PC 的访问 PIN").expect("modal open");
        app.press_key("Escape").expect("presses Escape");
        assert!(
            !app.screen()
                .texts().contains(&"输入 Lab PC 的访问 PIN"),
            "Escape must dismiss root_shell PIN modal"
        );

        // 2. Re-open; top-bar Settings button must be physically occluded by the lifted
        //    `root_shell` modal backdrop, and clicking the backdrop over the top bar dismisses
        //    the modal without opening Settings.
        app.press("Lab PC").expect("re-opens PIN prompt");
        app.wait_for("输入 Lab PC 的访问 PIN").expect("modal re-opened");
        let err = app
            .press("设置")
            .expect_err("top-bar Settings behind lifted PIN modal must be physically covered");
        assert!(
            err.contains("covered") || err.contains("pin-modal-backdrop"),
            "expected Settings press to be blocked by modal backdrop, got: {err}"
        );
        app.press_at("id:pin-modal-backdrop", point(px(10.0), px(10.0)))
            .expect("clicks dimmed modal backdrop over top chrome bar");
        assert!(
            !app.screen()
                .texts().contains(&"输入 Lab PC 的访问 PIN"),
            "clicking dimmed backdrop over top bar must dismiss PIN modal"
        );
        assert!(
            !app.screen().texts().contains(&"应用设置"),
            "top-bar Settings behind lifted PIN modal must not receive clicks"
        );

        // 3. On the real `root_shell`, both switching to a session tab and calling
        //    `apply_auto_connect` dismiss an open PIN modal so returning to Devices never pops it
        //    back up.
        static DISMISS_OBS: Mutex<Option<(bool, bool)>> = Mutex::new(None);
        *DISMISS_OBS.lock().unwrap() = None;

        #[component]
        fn RealRootDismissHarness() -> impl IntoElement {
            let st = AppState::init();
            let st_obs = st.clone();
            effect(move || {
                *DISMISS_OBS.lock().unwrap() = Some((
                    st_obs.active_tab.get().is_some(),
                    st_obs.pin_prompt_open.get(),
                ));
            });
            let st_tab = st.clone();
            let st_auto = st.clone();
            let st_home = st.clone();
            view()
                .flex_1()
                .child(crate::root_shell(st))
                .child(
                    view()
                        .flex_row()
                        .gap_2()
                        .child(
                            view()
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    st_tab.connect_lan("127.0.0.1".into(), 2, "111".into(), None);
                                })
                                .child(text("trigger-tab-switch")),
                        )
                        .child(
                            view()
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    st_auto.apply_auto_connect(
                                        crate::bridge::AutoConnectRequest::Lan {
                                            ip: "127.0.0.1".into(),
                                            port: 3,
                                            pin: "222".into(),
                                        },
                                    );
                                })
                                .child(text("trigger-auto-connect")),
                        )
                        .child(
                            view()
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    st_home.active_tab.set(None);
                                })
                                .child(text("back-to-devices")),
                        ),
                )
        }

        let mut cfg2 = EngineConfig::new(nsh_testing::windowed_root::<RealRootDismissHarness>());
        cfg2.environment.os = Os::Linux;
        let mut app2 = Headless::start(cfg2).expect("real root_shell harness starts");
        app2.wait_for("Lab PC").expect("seeded saved device visible in root_shell");

        // Tab switch dismisses modal.
        app2.press("Lab PC").expect("opens PIN prompt in root_shell");
        app2.wait_for("输入 Lab PC 的访问 PIN").expect("modal open before tab switch");
        assert_eq!(
            *DISMISS_OBS.lock().unwrap(),
            Some((false, true)),
            "pin_prompt_open must share PinPromptState signal"
        );
        app2.press("trigger-tab-switch").expect("opens session tab");
        app2.wait_for("127.0.0.1:2").expect("switched to session tab");
        assert_eq!(
            *DISMISS_OBS.lock().unwrap(),
            Some((true, false)),
            "tab switch must dismiss PIN prompt"
        );
        app2.press("back-to-devices").expect("returns to Devices dashboard");
        app2.wait_for("Lab PC").expect("returned to Devices dashboard");
        assert!(
            !app2.screen().texts().contains(&"输入 Lab PC 的访问 PIN"),
            "dismissed PIN modal must not reappear when returning from session tab"
        );

        // `apply_auto_connect` dismisses modal.
        app2.press("Lab PC").expect("re-opens PIN prompt before auto-connect");
        app2.wait_for("输入 Lab PC 的访问 PIN").expect("modal open before auto-connect");
        assert_eq!(*DISMISS_OBS.lock().unwrap(), Some((false, true)));
        app2.press("trigger-auto-connect").expect("triggers auto-connect");
        app2.wait_for("127.0.0.1:3").expect("auto-connect opened session tab");
        assert_eq!(
            *DISMISS_OBS.lock().unwrap(),
            Some((true, false)),
            "apply_auto_connect must dismiss PIN prompt"
        );
        app2.press("back-to-devices").expect("returns to Devices dashboard after auto-connect");
        app2.wait_for("Lab PC").expect("returned to Devices dashboard after auto-connect");
        assert!(
            !app2.screen().texts().contains(&"输入 Lab PC 的访问 PIN"),
            "dismissed PIN modal must not reappear after returning from auto-connect tab"
        );
    }

    #[test]
    fn headless_flash_copied_unmount_before_timer_fire_does_not_panic() {
        let _guard = crate::tests::test_config_lock();
        let _ = isolated_config_path("dashboard-flash-copied-unmount");

        static FLASH_OBS: Mutex<(bool, bool)> = Mutex::new((false, false));
        static OWNER_LIVE: Mutex<Option<bool>> = Mutex::new(None);
        *FLASH_OBS.lock().unwrap() = (false, false);
        *OWNER_LIVE.lock().unwrap() = None;

        #[component]
        fn FlashUnmountHarness() -> impl IntoElement {
            let st = AppState::init();
            st.set_config(AppConfig {
                direct_token: Some("111222".to_string()),
                ..Default::default()
            });
            let st_cond = st.clone();
            let st_login = st.clone();
            let st_dash = st.clone();

            when(
                move || st_cond.show_login.get(),
                move || login_card(st_login.clone()),
            )
            .otherwise(move || {
                let hu = HostCardUiState::new();
                let owner = hu.owner;
                *OWNER_LIVE.lock().unwrap() = Some(owner.is_live());
                let st_track = st_dash.clone();
                cleanup(move || {
                    let o = owner;
                    st_track.app_owner.run(|| {
                        spawn(async move {
                            next_frame().await;
                            *OWNER_LIVE.lock().unwrap() = Some(o.is_live());
                        });
                    });
                });
                let hu_obs = hu.clone();
                effect(move || {
                    *FLASH_OBS.lock().unwrap() =
                        (hu_obs.copied_lan.get(), hu_obs.copied_pin.get());
                });

                let st_card = st_dash.clone();
                let ps_card = st_dash.pin_prompt.clone();
                let hu_card = hu.clone();
                let st_open_login = st_dash.clone();
                view()
                    .flex_1()
                    .gap_2()
                    .child(dynamic(move || {
                        let pal = Palette::for_dark(st_card.dark_mode.get());
                        host_hero_card(st_card.clone(), ps_card.clone(), hu_card.clone(), pal)
                    }))
                    .child(
                        view()
                            .test_id("unmount-to-login-btn")
                            .role(AccessibilityRole::Button)
                            .on_press(move |_: &PressEvent| st_open_login.open_relay_login())
                            .child(text("切换到登录")),
                    )
            })
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<FlashUnmountHarness>());
        cfg.environment.os = Os::Linux;
        cfg.clock = nsh_core::time::Clock::manual(std::time::SystemTime::UNIX_EPOCH);
        let mut app = Headless::start(cfg).expect("headless engine starts");
        app.wait_for("切换到登录").expect("host hero card mounted");
        assert_eq!(*OWNER_LIVE.lock().unwrap(), Some(true));

        // Trigger both 2-second copy feedback timers, then unmount before they fire.
        app.press("id:host-copy-lan-btn")
            .expect("clicks copy LAN address");
        app.press("id:host-copy-pin-btn")
            .expect("clicks copy LAN PIN");
        assert_eq!(
            *FLASH_OBS.lock().unwrap(),
            (true, true),
            "both LAN and PIN copy flags must activate immediately"
        );

        // Unmount the dashboard branch by opening the login card within 2s.
        app.press("id:unmount-to-login-btn")
            .expect("switches to login view");
        app.wait_for("返回设备列表（局域网直连）")
            .expect("login card mounted");

        // Advance virtual clock well past the 2-second timer deadline: must NOT panic or error.
        app.fast_forward(std::time::Duration::from_secs(3))
            .expect("advancing past 2s flash timer after unmount must not panic");
        assert_eq!(
            *OWNER_LIVE.lock().unwrap(),
            Some(false),
            "HostCardUiState Owner must be disposed after unmount"
        );

        // Remount dashboard and verify the 2s timer still resets cleanly when staying mounted.
        app.press("返回设备列表（局域网直连）")
            .expect("returns to dashboard");
        app.wait_for("切换到登录").expect("host hero card remounted");
        assert_eq!(*OWNER_LIVE.lock().unwrap(), Some(true));
        app.press("id:host-copy-lan-btn")
            .expect("clicks copy LAN address after remount");
        assert_eq!(*FLASH_OBS.lock().unwrap(), (true, false));
        app.fast_forward(std::time::Duration::from_secs(3))
            .expect("advancing 3s while mounted resets copied_lan cleanly");
        assert_eq!(
            *FLASH_OBS.lock().unwrap(),
            (false, false),
            "copied_lan must reset to false after 2s when dashboard stays mounted"
        );
    }

    #[test]
    fn headless_device_three_dot_menu_opens_independent_tabs_and_hides_on_offline() {
        let _guard = crate::tests::test_config_lock();
        let _ = isolated_config_path("dashboard-three-dot-menu");

        static SESS_OBS: Mutex<Vec<(String, SessionMode)>> = Mutex::new(Vec::new());
        *SESS_OBS.lock().unwrap() = Vec::new();

        #[component]
        fn ThreeDotDashboardHarness() -> impl IntoElement {
            let st = AppState::init();
            st.set_config(AppConfig {
                server_host: "relay.example.com".into(),
                auth_token: Some("tok".into()),
                ..Default::default()
            });
            st.devices.set(vec![
                relaydesk_proto::DeviceInfo {
                    device_id: "dev-online".into(),
                    name: "Online Box".into(),
                    os: "linux".into(),
                    lan_addrs: Vec::new(),
                    direct_port: None,
                    online: true,
                    last_seen_ms: 0,
                },
                relaydesk_proto::DeviceInfo {
                    device_id: "dev-offline".into(),
                    name: "Offline Box".into(),
                    os: "windows".into(),
                    lan_addrs: Vec::new(),
                    direct_port: None,
                    online: false,
                    last_seen_ms: 0,
                },
            ]);
            st.lan_peers.set(vec![DiscoveredLanPeer {
                device_id: "lan-peer-2".into(),
                name: "LAN Peer".into(),
                os: "windows".into(),
                ip: "127.0.0.1".into(),
                direct_port: 2,
                pin_configured: true,
            }]);
            let st_obs = st.clone();
            effect(move || {
                let items = st_obs
                    .sessions
                    .get()
                    .into_iter()
                    .map(|s| (s.target_key, s.mode))
                    .collect();
                *SESS_OBS.lock().unwrap() = items;
            });
            let st_home = st.clone();
            let st_modal = st.clone();
            view()
                .flex_1()
                .relative()
                .child(devices_dashboard(st))
                .child(pin_prompt_modal(st_modal))
                .child(
                    view()
                        .test_id("reset-home-btn")
                        .role(AccessibilityRole::Button)
                        .on_press(move |_: &PressEvent| st_home.active_tab.set(None))
                        .child(text("back-home")),
                )
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<ThreeDotDashboardHarness>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("Online Box").expect("online device visible");
        app.wait_for("Offline Box").expect("offline device visible");
        app.wait_for("LAN Peer").expect("lan peer visible");

        // 1. Offline device hides `⋮` and clicking it does not open a session.
        assert!(
            app.press("id:device-more-relay-dev-offline").is_err(),
            "offline device must hide three-dot menu button"
        );
        let _ = app.press("Offline Box");
        assert!(SESS_OBS.lock().unwrap().is_empty());

        // 2. Clicking the online device row directly connects Desktop.
        app.press("Online Box").expect("row click opens Desktop");
        assert_eq!(
            *SESS_OBS.lock().unwrap(),
            vec![("relay:dev-online".into(), SessionMode::Desktop)]
        );

        // 3. Open `⋮` menu on Online Box -> Escape dismisses, backdrop dismisses.
        app.press("id:device-more-relay-dev-online")
            .expect("opens three-dot menu");
        app.wait_for("切换至远程桌面").expect("desktop shows switch label");
        app.wait_for("远程终端").expect("shows terminal option");
        app.wait_for("文件传输").expect("shows file transfer option");
        app.press_key("Escape").expect("escape dismisses menu");
        assert!(!app.screen().texts().contains(&"切换至远程桌面"));

        app.press("id:device-more-relay-dev-online")
            .expect("reopens three-dot menu");
        app.wait_for("远程终端").expect("menu visible");
        app.press_at("id:device-menu-backdrop", point(px(10.0), px(10.0)))
            .expect("backdrop dismisses menu");
        assert!(!app.screen().texts().contains(&"远程终端"));

        // 4. Open Terminal and FileTransfer independently on the SAME device (3 concurrent tabs).
        app.press("id:device-more-relay-dev-online")
            .expect("opens menu for terminal");
        app.press("远程终端").expect("launches standalone terminal");
        app.press("id:device-more-relay-dev-online")
            .expect("opens menu for file transfer");
        app.press("文件传输").expect("launches standalone file transfer");
        assert_eq!(
            *SESS_OBS.lock().unwrap(),
            vec![
                ("relay:dev-online".into(), SessionMode::Desktop),
                ("relay:dev-online".into(), SessionMode::Terminal),
                ("relay:dev-online".into(), SessionMode::FileTransfer),
            ]
        );

        // 5. LAN peer without saved PIN selecting Terminal via `⋮` passes mode through PIN modal.
        app.press("id:device-more-lan-127.0.0.1:2")
            .expect("opens LAN three-dot menu");
        app.press("远程终端").expect("opens PIN modal for LAN terminal");
        app.wait_for("输入 LAN Peer 的访问 PIN")
            .expect("PIN modal visible");
        app.type_text("输入对方 PIN 码", "654321")
            .expect("types LAN PIN");
        app.press("立即连接").expect("submits LAN terminal PIN");
        assert!(
            SESS_OBS
                .lock()
                .unwrap()
                .contains(&("lan:127.0.0.1:2".into(), SessionMode::Terminal)),
            "PIN modal must launch LAN session in Terminal mode"
        );
    }
