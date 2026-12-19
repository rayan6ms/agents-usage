//! Render the real UI without creating a native window, using D-Bus, or reading
//! user accounts. Optional PPM screenshots go to AGENTS_USAGE_UI_TEST_OUTPUT.
use super::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;
use slint::Model;

struct HeadlessPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn snapshot(ui: &MainWindow, window: &MinimalSoftwareWindow, label: &str, scale: f32) {
    snapshot_at_width(ui, window, label, scale, 360.0);
}

fn snapshot_at_width(ui: &MainWindow, window: &MinimalSoftwareWindow, label: &str, scale: f32, width: f32) {
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: scale });
    sync_provider_icons(ui);
    // Simulate the native resize requested by show_settings/show_dashboard.
    window.set_size(slint::LogicalSize::new(width, ui.get_desired_height_px()));
    let pixels = ui.window().take_snapshot().expect("render headless UI");
    // The software backend truncates the logical-to-physical conversion.
    assert_eq!(pixels.width(), (width * scale) as u32);
    assert_eq!(pixels.height(), (ui.get_desired_height_px() * scale) as u32);
    if let Some(directory) = std::env::var_os("AGENTS_USAGE_UI_TEST_OUTPUT") {
        use std::io::Write;
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let mut file = std::fs::File::create(directory.join(format!("{label}-{scale}.ppm"))).unwrap();
        writeln!(file, "P6\n{} {}\n255", pixels.width(), pixels.height()).unwrap();
        let rgb: Vec<u8> = pixels.as_slice().iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        file.write_all(&rgb).unwrap();
    }
}

#[test]
fn settings_grows_from_one_account_and_back_restores_dashboard() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(HeadlessPlatform(window.clone()))).unwrap();
    let ui = MainWindow::new().unwrap();
    ui.set_motion_enabled(false);
    let now = chrono::Utc::now().timestamp();
    let records = Arc::new(Mutex::new(vec![AccountRecord {
        id: "test-account".into(), home: PathBuf::new(), provider_id: "openai".into(),
        display_name: "Personal".into(), color_name: "cyan".into(), enabled: true,
        pin_short: false, expanded: false, name_revealed: false, email_revealed: false,
        confirm_credit_id: String::new(), last_error: None,
        snapshot: Some(UsageSnapshot {
            quota_identity: None,
            email: Some("personal@example.com".into()), plan_type: Some("plus".into()),
            bucket_name: None,
            windows: vec![
                crate::domain::RateWindow {
                    pool_id: None,
                    label: Some("Weekly".into()), used_percent: 25.0, duration_mins: Some(10_080),
                    resets_at: Some(now + 2 * 24 * 60 * 60 + 23 * 60 * 60),
                },
                crate::domain::RateWindow {
                    pool_id: None,
                    label: Some("5-hour".into()), used_percent: 55.0, duration_mins: Some(300),
                    resets_at: Some(now + 4 * 60 * 60 + 25 * 60),
                },
            ],
            reset_available_count: 0, reset_credits: Vec::new(), fetched_at: None,
        }),
    }]));
    let config = Arc::new(Mutex::new(AppConfig::default()));
    let anchor = Arc::new(Mutex::new(None));
    let native_xid = Arc::new(Mutex::new(None));
    render_ui(&ui, &records, &config, &anchor, None);
    assert!(!ui.get_has_antigravity_account());
    let compact_height = ui.get_dashboard_height_px();
    assert!(compact_height < 520.0);
    show_dashboard(&ui, None, &native_xid);
    snapshot(&ui, &window, "dashboard", 1.0);

    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        show_settings(&ui, None, &native_xid);
        assert!(ui.get_settings_visible());
        assert_eq!(ui.get_settings_height_px(), 520.0);
        assert_eq!(ui.get_desired_height_px(), 520.0);
        render_ui(&ui, &records, &config, &anchor, None);
        assert_eq!(ui.get_desired_height_px(), 520.0, "refresh must not shrink settings");
        snapshot(&ui, &window, "settings", scale);
        show_dashboard(&ui, None, &native_xid);
        assert!(!ui.get_settings_visible());
        assert_eq!(ui.get_desired_height_px(), compact_height);
    }
    snapshot(&ui, &window, "dashboard-back", 1.0);
    records.lock().unwrap()[0].expanded = true;
    render_ui(&ui, &records, &config, &anchor, None);
    show_dashboard(&ui, None, &native_xid);
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        snapshot(&ui, &window, "dashboard-expanded", scale);
    }
    // Bold, colored countdowns use different glyph metrics from the labels.
    // Match the narrower window in the reported screenshot as well as fractional scaling.
    config.lock().unwrap().color_reset_timers = true;
    render_ui(&ui, &records, &config, &anchor, None);
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        snapshot_at_width(&ui, &window, "dashboard-colored", scale, 355.0);
    }
    config.lock().unwrap().show_reset_clock_time = true;
    config.lock().unwrap().reset_clock_24_hour = false;
    render_ui(&ui, &records, &config, &anchor, None);
    let clock_row = ui.get_accounts().row_data(0).unwrap();
    assert!(clock_row.long_reset_text.contains('(') && (clock_row.long_reset_text.ends_with("am)") || clock_row.long_reset_text.ends_with("pm)")));
    assert!(clock_row.short_reset_text.contains('(') && (clock_row.short_reset_text.ends_with("am)") || clock_row.short_reset_text.ends_with("pm)")));
    for scale in [1.0, 2.0] {
        snapshot_at_width(&ui, &window, "dashboard-clock-12h", scale, 355.0);
    }
    show_settings(&ui, None, &native_xid);
    snapshot(&ui, &window, "settings-clock-12h", 1.0);
    config.lock().unwrap().reset_clock_24_hour = true;
    render_ui(&ui, &records, &config, &anchor, None);
    let clock_24_row = ui.get_accounts().row_data(0).unwrap();
    assert!(clock_24_row.long_reset_text.contains('(') && !clock_24_row.long_reset_text.ends_with("am)") && !clock_24_row.long_reset_text.ends_with("pm)"));
    show_dashboard(&ui, None, &native_xid);
    snapshot_at_width(&ui, &window, "dashboard-clock-24h", 1.0, 355.0);
    config.lock().unwrap().show_reset_clock_time = false;
    render_ui(&ui, &records, &config, &anchor, None);
    records.lock().unwrap()[0].enabled = false;
    render_ui(&ui, &records, &config, &anchor, None);
    show_settings(&ui, None, &native_xid);
    assert_eq!(ui.get_desired_height_px(), 520.0);
    snapshot(&ui, &window, "settings-disabled", 1.0);


    let template = records.lock().unwrap()[0].clone();
    *records.lock().unwrap() = [
        ("antigravity", "Antigravity"),
        ("openai", "Codex"),
        ("anthropic", "Claude"),
        ("cursor", "Cursor"),
        ("xai", "Grok"),
        ("opencode", "OpenCode"),
        ("google", "Gemini"),
    ].into_iter().enumerate().map(|(index, (provider, name))| {
        let mut account = template.clone();
        account.id = provider.into();
        account.display_name = name.into();
        account.provider_id = provider.into();
        account.enabled = true;
        account.expanded = index == 0;
        let snapshot = account.snapshot.as_mut().unwrap();
        snapshot.email = None;
        snapshot.plan_type = if index == 0 { Some("Google AI Pro".into()) } else { None };
        snapshot.windows[0].resets_at = Some(now + 6 * 86_400 + 23 * 3_600);
        if index == 0 {
            snapshot.windows[1].resets_at = None;
            let mut third_party = snapshot.windows[0].clone();
            third_party.label = Some("Claude/GPT weekly".into());
            third_party.used_percent = 10.0;
            third_party.resets_at = None;
            snapshot.windows.push(third_party);
            let mut third_party_short = snapshot.windows[1].clone();
            third_party_short.label = Some("Claude/GPT 5-hour".into());
            third_party_short.used_percent = 0.0;
            third_party_short.resets_at = None;
            snapshot.windows.push(third_party_short);
        }
        account
    }).collect();
    render_ui(&ui, &records, &config, &anchor, None);
    assert!(ui.get_has_antigravity_account());
    show_dashboard(&ui, None, &native_xid);
    let antigravity = ui.get_accounts().row_data(0).unwrap();
    assert_eq!(antigravity.provider_id.as_str(), "antigravity");
    assert!(antigravity.has_long_reset_time);
    assert!(antigravity.long_reset_text.starts_with("6d 23h"));
    assert_eq!(antigravity.detail_limits.row_count(), 2);
    config.lock().unwrap().show_antigravity_third_party_limits = false;
    render_ui(&ui, &records, &config, &anchor, None);
    assert_eq!(ui.get_accounts().row_data(0).unwrap().detail_limits.row_count(), 0);
    config.lock().unwrap().show_antigravity_third_party_limits = true;
    render_ui(&ui, &records, &config, &anchor, None);
    for scale in [1.0, 1.25, 2.0] {
        snapshot_at_width(&ui, &window, "dashboard-provider-icons", scale, 355.0);
        let expected_px = (PROVIDER_ICON_LOGICAL_PX * scale).round() as u32;
        let icons = ProviderIcons::get(&ui);
        assert_eq!(icons.get_rendered_px(), expected_px as i32);
        assert_eq!(icons.get_openai().size(), slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(expected_px, expected_px).size());
        assert_eq!(icons.get_antigravity().size(), slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(expected_px, expected_px).size());
        assert_eq!(icons.get_google().size(), slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(expected_px, expected_px).size());
    }

    ui.set_update_version("0.5.11".into());
    ui.set_update_state("available".into());
    snapshot_at_width(&ui, &window, "dashboard-update-available", 2.0, 360.0);
    ui.set_update_state("updating".into());
    snapshot_at_width(&ui, &window, "dashboard-updating", 2.0, 360.0);
    ui.set_update_state("idle".into());

    // Two disabled native sign-ins share their quota IDs with two active proxy credentials.
    *records.lock().unwrap() = (0..4).map(|i| {
        let proxy = i >= 2;
        let owner = i % 2;
        let mut account = template.clone();
        account.id = format!("source-{i}");
        account.home = format!("/fixture/{}/{owner}.json", if proxy { "proxy" } else { "native" }).into();
        account.provider_id = if proxy { "cliproxyapi:codex" } else { "openai" }.into();
        account.display_name = format!("Account {owner}");
        account.enabled = proxy;
        account.expanded = false;
        account.color_name = ["cyan", "orange"][owner].into();
        account.snapshot.as_mut().unwrap().quota_identity = Some(format!("openai:{owner}"));
        account
    }).collect();
    config.lock().unwrap().group_cliproxyapi_accounts = true;
    render_ui(&ui, &records, &config, &anchor, None);
    assert_eq!(ui.get_accounts().row_count(), 4);
    assert_eq!(ui.get_dashboard_accounts().row_count(), 1);
    let group = ui.get_dashboard_accounts().row_data(0).unwrap();
    assert_eq!(group.email.as_str(), "2 accounts");
    assert_eq!(group.long_segments.row_count(), 2);
    assert_eq!(group.short_segments.row_count(), 2);
    snapshot(&ui, &window, "dashboard-proxy", 1.0);

    config.lock().unwrap().expanded_cliproxyapi_groups.push(group.id.to_string());
    render_ui(&ui, &records, &config, &anchor, None);
    let rows = ui.get_dashboard_accounts();
    assert_eq!(rows.row_count(), 3);
    for index in 1..=2 {
        let row = rows.row_data(index).unwrap();
        assert!(row.is_proxy && !row.is_group && row.enabled);
        assert_eq!(row.id.as_str(), format!("source-{}", index + 1));
    }
    snapshot(&ui, &window, "dashboard-proxy-expanded", 1.0);
}
