use super::*;
use crate::assets::inventory_ui::{InventorySort, InventorySortColumn, filtered_inventory};
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{Model, ModelExt, ModelRc, VecModel};
use std::{cell::Cell, rc::Rc};

struct Headless(Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.0.replace(Some(w.clone()));
        Ok(w)
    }
}

fn asset(i: usize) -> ReferencedAsset {
    let path = format!("Provider/Product/Scenery/Bridge_{i:05}.bin");
    ReferencedAsset {
        path_search: path.to_lowercase(),
        path,
        usage_count: i % 3,
        missing: i % 2 == 0,
        uses: vec![],
    }
}

#[test]
fn inventory_order_and_unicode_filters() {
    let mut assets: Vec<_> = (0..5).map(asset).collect();
    assets[2].uses.push(AssetUse {
        source_file: RouteFile::Path("Scenery/Test.bin".into()),
        tile: "тайл Север".into(),
        tile_search: "тайл север".into(),
        source_file_search: "scenery/test.bin".into(),
        count: 2,
        tile_kind: TileKind::Scenery,
        kind: AssetKind::Scenery,
    });
    let mut sort = InventorySort::default();
    assert_eq!(
        filtered_inventory(&assets, " СЕВЕР ", sort, true, true),
        [2]
    );
    assert_eq!(
        filtered_inventory(&assets, "TEST.bin", sort, false, false),
        [2]
    );
    sort.descending = true;
    assert_eq!(
        filtered_inventory(&assets, "", sort, true, false),
        [4, 2, 0]
    );
    sort.column = InventorySortColumn::Usage;
    assert_eq!(
        filtered_inventory(&assets, "", sort, false, false),
        [2, 1, 4, 0, 3]
    );
    assert!(filtered_inventory(&assets, "none", sort, false, false).is_empty());
    let row = crate::assets::inventory_ui::inventory_row(&assets[2]);
    assert_eq!(row.row_data(2).unwrap().text, "Север (2)");
}

#[test]
fn render_windows_and_large_inventory() {
    let current = Rc::new(RefCell::new(None));
    slint::platform::set_platform(Box::new(Headless(current.clone()))).unwrap();
    let render = |name: &str, width: usize, height: usize| {
        let window = current.borrow().as_ref().unwrap().clone();
        window.set_size(slint::PhysicalSize::new(width as u32, height as u32));
        window.request_redraw();
        let mut pixels = vec![slint::Rgb8Pixel::new(0, 0, 0); width * height];
        assert!(window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, width);
        }));
        assert!(pixels.iter().any(|p| *p != pixels[0]), "{name} was blank");
        let dark = pixels
            .iter()
            .filter(|p| p.r < 110 && p.g < 110 && p.b < 110)
            .count();
        assert!(dark > pixels.len() / 2, "{name} lost its dark palette");
        if name == "main" {
            let green = pixels
                .iter()
                .filter(|p| p.g > 150 && p.g > p.b.saturating_add(40))
                .count();
            assert!(green > 1000, "primary button lost its green accent");
        }
        if std::env::var_os("TSC_UI_SNAPSHOTS").is_some() {
            let bytes: Vec<_> = pixels.iter().flat_map(|p| [p.b, p.g, p.r, 255]).collect();
            std::fs::write(format!("target/{name}-{width}-{height}.bgra"), bytes).unwrap();
        }
    };
    let main = MainWindow::new().unwrap();
    apply_accent(&main);
    main.set_route_items(ModelRc::new(VecModel::from(vec![RouteItem {
        name: "Northern Railway".into(),
        ..Default::default()
    }])));
    main.set_selected_route(0);
    main.set_selected_route_name("Northern Railway".into());
    main.set_selected_route_id("abde4352-0fc0-4b54-a4ad-dbc98ec76d17".into());
    main.set_show_log(true);
    main.set_has_result(true);
    main.set_inventory_count(50000);
    main.set_missing_assets_count(1234);
    if std::env::var_os("TSC_UI_SNAPSHOTS").is_some() {
        crate::i18n::set_language(crate::i18n::Language::Ru);
    }
    let replacement = crate::replacement_view(&crate::assets::ReplacementStatus {
        stage: crate::assets::ReplacementStage::Preparing,
        file: "+000123-000045.bin".into(),
        total: 1147,
        prepared: 860,
        installed: 0,
        references: 72056,
        expected: 90427,
        elapsed: 12,
        backups: 0,
    });
    main.set_replacement(replacement.clone());
    main.show().unwrap();
    render("main", 960, 600);
    // Simulate the native backend publishing a blue system accent on window creation.
    slint::private_unstable_api::ensure_context()
        .unwrap()
        .set_accent_color(slint::Color::from_rgb_u8(0, 120, 215));
    slint::platform::update_timers_and_animations();
    render("main", 1280, 800);
    main.hide().unwrap();

    let inv = AssetInventoryWindow::new().unwrap();
    let mut state = app::app_controller::AssetInventoryWindowState::default();
    state.assets = Arc::new((0..50_000).map(asset).collect());
    InventoryController::update_inventory_view(&inv, &mut state);
    let count = Rc::new(Cell::new(0));
    let calls = count.clone();
    inv.set_inventory_rows(ModelRc::new(inv.get_inventory_rows().map(move |row| {
        calls.set(calls.get() + 1);
        row
    })));
    inv.set_replacement(replacement.clone());
    inv.show().unwrap();
    render("inventory", 1000, 600);
    eprintln!("Slint row requests for 50,000 rows: {}", count.get());
    assert!((1..500).contains(&count.get()));
    inv.set_selected_asset(42);
    state.sort.descending = true;
    InventoryController::update_inventory_view(&inv, &mut state);
    assert_eq!(inv.get_selected_asset(), 49957);
    state.search = "bridge_00001".into();
    InventoryController::update_inventory_view(&inv, &mut state);
    assert_eq!(inv.get_selected_asset(), -1);
    assert_eq!(inv.get_inventory_rows().row_count(), 1);
    inv.hide().unwrap();

    macro_rules! check {
        ($name:ident, $w:expr,$h:expr) => {{
            let window = $name::new().unwrap();
            window.show().unwrap();
            render(stringify!($name), $w, $h);
            window.hide().unwrap();
        }};
    }
    let settings = SettingsWindow::new().unwrap();
    settings.set_language_options(crate::app::settings_controller::language_labels());
    settings.set_game_path(r"X:\SteamLibrary\steamapps\common\RailWorks".into());
    settings.set_locoswap_path(
        r"E:\Документы\GitHub\LocoSwap\LocoSwap\bin\Release\LocoSwap.exe".into(),
    );
    settings.set_serz_presets(ModelRc::new(VecModel::from(vec!["16".into()])));
    settings.set_hide_quick_drive_free_roam(true);
    settings.show().unwrap();
    render("SettingsWindow", 650, 384);
    render("SettingsWindow", 520, 384);
    for (index, label) in [(1, "English"), (2, "Deutsch"), (0, "Русский")] {
        settings.set_language_index(index);
        assert_eq!(
            settings
                .get_language_options()
                .row_data(index as usize)
                .unwrap(),
            label
        );
    }
    settings.hide().unwrap();
    check!(IncompleteFoldersWindow, 850, 520);
    check!(ScenarioWindow, 960, 560);
    let missing = MissingAssetsWindow::new().unwrap();
    missing.set_replacement(replacement);
    missing.show().unwrap();
    render("MissingAssetsWindow", 700, 400);
    missing.hide().unwrap();
    check!(ApAssetPickerWindow, 620, 420);
    check!(RoutePropertiesWarningWindow, 600, 300);
    if std::env::var_os("TSC_UI_SNAPSHOTS").is_some() {
        crate::i18n::set_language(crate::i18n::Language::Ru);
    }
    let controller =
        auditor::AuditorController::new(Arc::new(Mutex::new(app::CheckerApp::default())));
    controller.bind(main.as_weak());
    let audit = &controller.window;
    audit.show().unwrap();
    render("FolderAuditorWindow", 900, 620);
    audit.set_is_scan_completed(true);
    audit.set_scan_stats("Total 141.34 s   Walk 13.06 s   Index 123.27 s\nFiles 362.52   AP 26.99\nSources cached 544488".into());
    audit.set_folder_path(r"X:\SteamLibrary\steamapps\common\RailWorks\Assets\AP".into());
    audit.set_count_all(50304);
    audit.set_count_missing(1045);
    audit.set_count_unchecked(441);
    audit.set_current_filter(AuditorFilter::Missing);
    audit.set_filtered_rows(ModelRc::new(VecModel::from(vec![BrokenResourceItem {
        source_dir: r"Assets\AP\Class66\Engine\".into(),
        source_name: "Engine.bin".into(),
        expected_path: r"AP\Class66\Textures\Body.TgPcDx".into(),
        kind_str: "Texture".into(),
        is_issue: true,
        ..Default::default()
    }])));
    audit.set_selected_row_index(0);
    audit.set_selected_path(
        r"X:\SteamLibrary\steamapps\common\RailWorks\Assets\AP\Class66\Engine\Engine.bin".into(),
    );
    audit.set_can_edit(true);
    audit.set_can_reveal(true);
    audit.set_has_missing_file_selected(true);
    audit.set_incoming_refs(ModelRc::new(VecModel::from(vec![RefLinkItem::default()])));
    render("auditor-selected", 900, 620);
    audit.set_stats_expanded(true);
    audit.set_links_expanded(true);
    render("auditor-expanded", 900, 620);
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("engine.bin");
    std::fs::write(&source, b"<root/>").unwrap();
    controller.state.lock().unwrap().all_items = Arc::new(vec![auditor::BrokenResourceRef {
        parent_file: source.clone(),
        expected_path: tmp.path().join("missing.TgPcDx"),
        all_parents: vec![source.clone()],
        kind: auditor::AssetResourceKind::Texture,
        count: 1,
        reason: String::new(),
    }]);
    audit.invoke_filter_changed(AuditorFilter::Missing);
    assert_eq!(audit.get_selected_row_index(), -1);
    audit.invoke_row_selected(0);
    assert!(
        audit.get_can_edit() && audit.get_can_reveal() && audit.get_has_missing_file_selected()
    );
    assert_eq!(audit.get_selected_path().as_str(), source.to_string_lossy());
    audit.invoke_sort_column(2);
    assert!(audit.get_selected_path().is_empty() && !audit.get_can_edit());
    audit.invoke_row_selected(0);
    audit.invoke_filter_changed(AuditorFilter::Unchecked);
    assert_eq!(audit.get_selected_row_index(), -1);
    assert_eq!(audit.get_filtered_rows().row_count(), 0);
    let reason = "0x743  </FrontCouplingReceivingPoint> → </RearCouplingReceivingPoint>";
    controller.state.lock().unwrap().all_items = Arc::new(vec![auditor::BrokenResourceRef {
        parent_file: source.clone(),
        expected_path: source.clone(),
        all_parents: vec![],
        kind: auditor::AssetResourceKind::Unchecked,
        count: 1,
        reason: reason.into(),
    }]);
    audit.invoke_filter_changed(AuditorFilter::Unchecked);
    audit.invoke_row_selected(0);
    assert!(
        !audit
            .get_filtered_rows()
            .row_data(0)
            .unwrap()
            .expected_path
            .contains("0x743")
    );
    assert_eq!(audit.get_technical_error().as_str(), reason);
    assert!(!audit.get_details_expanded());
    audit.set_stats_expanded(false);
    audit.set_details_expanded(true);
    render("auditor-diagnostic", 900, 620);
    audit.invoke_sort_column(2);
    assert!(audit.get_technical_error().is_empty() && !audit.get_details_expanded());
    audit.hide().unwrap();
    check!(EditorDuplicatesWindow, 980, 600);
    check!(GeoHardlinkWindow, 980, 600);
    let texture = TextureViewerWindow::new().unwrap();
    texture.set_texture_labels(ModelRc::new(VecModel::from(vec![
        "1 · Paint".into(),
        "2 · Glass".into(),
    ])));
    texture.set_backup_labels(ModelRc::new(VecModel::from(vec![
        ".bak2".into(),
        ".bak".into(),
    ])));
    texture.set_saved_name("Provider\\Product\\Paint".into());
    texture.set_texture_name("Provider\\Product\\Paint_2".into());
    texture.set_bg_mode(3);
    texture.set_mip_label("Mip 1/11 (1024×1024)".into());
    texture.set_info_text("1024 × 1024 · DXT5".into());
    assert!(texture.get_dirty());
    texture.show().unwrap();
    render("TextureViewerWindow", 980, 780);
    texture.set_texture_name(texture.get_saved_name());
    assert!(!texture.get_dirty());
    texture.hide().unwrap();
    let geo = GeoViewerWindow::new().unwrap();
    geo.set_status_text("".into());
    geo.set_selected_batch(0);
    geo.set_material_texture(0);
    geo.set_material_info("Body · LOD0 · 32 △\n#0 Paint\nTrainBasicObjectDiffuse · Opaque · α 0.50\nPaint.TgPcDx 1024×1024".into());
    geo.set_lods(ModelRc::new(VecModel::from(vec![
        "LOD0".into(),
        "LOD2".into(),
    ])));
    geo.set_model_name("Body.GeoPcDx".into());
    geo.show().unwrap();
    render("GeoViewerWindow", 960, 600);
    geo.hide().unwrap();
}

#[test]
#[ignore = "requires a configured RailWorks installation"]
fn profile_startup() {
    use std::time::Instant;
    let current = Rc::new(RefCell::new(None));
    slint::platform::set_platform(Box::new(Headless(current.clone()))).unwrap();
    let app = app::CheckerApp::default();
    let main = MainWindow::new().unwrap();
    main.show().unwrap();
    let t = Instant::now();
    let data =
        routes::scan_routes_with_cache(&app.clean_rw_path(), &app.ignored_route_ids, true, 4, None)
            .unwrap();
    eprintln!(
        "routes {} cached {} {:?}",
        data.result.routes.len(),
        data.from_cache,
        t.elapsed()
    );
    let window = current.borrow().as_ref().unwrap().clone();
    window.set_size(slint::PhysicalSize::new(1280, 800));
    let mut buffer = vec![slint::Rgb8Pixel::new(0, 0, 0); 1280 * 800];
    routes::init();
    let t = Instant::now();
    let rows = data.result.routes.iter().collect::<Vec<_>>();
    main.set_route_items(routes::route_model(&rows, true));
    main.set_selected_route(0);
    eprintln!("model {:?}", t.elapsed());
    window.request_redraw();
    assert!(window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, 1280);
    }));
    eprintln!(
        "model + first software frame {:?}, thumbnail requests {}",
        t.elapsed(),
        routes::pending_icons()
    );
}
