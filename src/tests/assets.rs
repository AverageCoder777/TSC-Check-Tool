use super::{
    TEMP_WORK_DIRECTORY_PREFIX, collect_route_files, leftover_temporary_work_directories,
    referenced_geometry_paths,
};
use std::path::Path;

#[path = "mass_replacement.rs"]
mod mass_replacement;

/// Кэш разбора: повторная проверка берёт неизменившиеся файлы из кэша.
#[test]
fn rechecks_route_using_analysis_cache() {
    let temp = tempfile::tempdir().unwrap();
    let route = temp.path().join("route");
    let scenery = route.join("Scenery");
    std::fs::create_dir_all(&scenery).unwrap();
    let first = scenery.join("+000000+000000.xml");
    let second = scenery.join("+000000+000001.xml");
    std::fs::write(
            &first,
            "<Provider>First</Provider><Product>ProductA</Product><BlueprintID>Scenery\\one.xml</BlueprintID>\
             <Provider>First</Provider><Product>ProductA</Product><BlueprintID>Scenery\\one.xml</BlueprintID>",
        )
        .unwrap();
    std::fs::write(
            &second,
            "<Provider>Second</Provider><Product>ProductB</Product><BlueprintID>Scenery\\two.xml</BlueprintID>",
        )
        .unwrap();
    let assets = temp.path().join("Assets");
    std::fs::create_dir_all(&assets).unwrap();

    let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
    assert_eq!(check.asset_inventory.len(), 2);
    assert!(crate::assets::analysis_cache::cache_path(&route).is_file());
    // Счётчик использований считает каждое вхождение, а не только файлы.
    let first_asset = check
        .asset_inventory
        .iter()
        .find(|asset| asset.path == "First/ProductA/Scenery/one.bin")
        .expect("asset must be included in the inventory");
    assert_eq!(first_asset.uses.iter().map(|u| u.count).sum::<u32>(), 2);

    // Файлы не менялись — всё берётся из кэша.
    let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
    assert_eq!(check.asset_inventory.len(), 2);
    let first_asset = check
        .asset_inventory
        .iter()
        .find(|asset| asset.path == "First/ProductA/Scenery/one.bin")
        .expect("asset must be included in the inventory");
    assert_eq!(first_asset.uses.iter().map(|u| u.count).sum::<u32>(), 2);

    // Один файл изменился: пересобирается только он.
    std::fs::write(
            &second,
            "<Provider>Second</Provider><Product>ProductB</Product><BlueprintID>Scenery\\two-new.xml</BlueprintID>",
        )
        .unwrap();
    let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
    assert_eq!(check.asset_inventory.len(), 2);
    let paths: Vec<&str> = check
        .asset_inventory
        .iter()
        .map(|asset| asset.path.as_str())
        .collect();
    assert!(
        paths.contains(&"Second/ProductB/Scenery/two-new.bin"),
        "{paths:?}"
    );
}

/// Архивы .ap распаковываются: без них список ассетов остаётся пустым.
#[test]
fn extracts_route_archives() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let route = temp.path();
    let archive_path = route.join("MainContent.ap");
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "Networks/Loft Tiles/+000000+000000.bin",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"data").unwrap();
        zip.finish().unwrap();
    }

    let members = super::collect_archive_members(route, false).unwrap();
    assert_eq!(members.len(), 1);
    assert!(
        members[0].file_name().ends_with("+000000+000000.bin"),
        "запись архива должна сохранять имя файла"
    );
}

/// Файл рядом с архивом перекрывает одноимённый файл из архива.
#[test]
fn files_outside_archive_override_archive_members() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let route = temp.path();
    {
        let file = std::fs::File::create(route.join("MainContent.ap")).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "Scenery/route.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"<root/>").unwrap();
        zip.finish().unwrap();
    }
    let members = super::collect_archive_members(route, false).unwrap();
    let inside = members[0].route_name(route).unwrap();
    assert_eq!(inside, "Scenery/route.xml");

    // Тот же файл рядом с архивом: игра читает его вместо файла из архива.
    let outside = route.join("Scenery/route.xml");
    std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
    std::fs::write(&outside, b"<root/>").unwrap();
    let name = crate::common::domain::RouteFile::Path(outside)
        .route_name(route)
        .unwrap();
    assert!(name.eq_ignore_ascii_case(&inside));
}

/// Изменённый файл из архива кладётся рядом с архивом: так он перекроет
/// оригинал, а сам архив останется нетронутым.
#[test]
fn changed_archive_file_is_installed_next_to_the_archive() {
    let temp = tempfile::tempdir().unwrap();
    let route = temp.path();
    let inside = crate::common::domain::RouteFile::Archive {
        archive: route.join("MainContent.ap"),
        name: "Scenery/route.xml".to_owned(),
        stamp: None,
    };
    let target = inside.install_target(route);
    assert_eq!(target, route.join("Scenery/route.xml"));
}

/// Ссылки на составы лежат внутри iRailVehicleBlueprint: такие ассеты —
/// файлы поездов, а не объекты маршрута.
#[test]
fn detects_vehicle_references_by_their_context() {
    let xml = r#"
            <root>
                <SceneryRenderBlueprint>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID><iBlueprintLibrary-cBlueprintSetID>
                            <Provider d:type="cDeltaString">Prov</Provider>
                            <Product d:type="cDeltaString">Prod</Product>
                        </iBlueprintLibrary-cBlueprintSetID></BlueprintSetID>
                        <BlueprintID d:type="cDeltaString">Scenery/House.bin</BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </SceneryRenderBlueprint>
                <iRailVehicleBlueprint>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID><iBlueprintLibrary-cBlueprintSetID>
                            <Provider d:type="cDeltaString">Loco</Provider>
                            <Product d:type="cDeltaString">Wagons</Product>
                        </iBlueprintLibrary-cBlueprintSetID></BlueprintSetID>
                        <BlueprintID d:type="cDeltaString">Trains/Loco.bin</BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </iRailVehicleBlueprint>
            </root>
        "#;
    let references = crate::assets::reference::extract_asset_references_with_locations(xml);
    assert_eq!(references.len(), 2);
    assert_eq!(
        references[0].kind,
        crate::common::domain::AssetKind::Scenery
    );
    assert_eq!(
        references[1].kind,
        crate::common::domain::AssetKind::Vehicle
    );
}

/// Замена ассета в маршруте, упакованном в .ap: файл из архива читается
/// прямо из zip, а изменённая копия кладётся рядом с архивом.
#[test]
fn replaces_asset_in_route_packed_into_archive() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let route = temp.path();
    std::fs::write(route.join("RouteProperties.xml"), "<cRouteProperties/>").unwrap();
    let archive = route.join("MainContent.ap");
    {
        let file = std::fs::File::create(&archive).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "Scenery/Grass.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(
                br#"<root xmlns:d="http://schemas.microsoft.com/ado/2007/08/dataservices"><SceneryRenderBlueprint><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID><Provider d:type="cDeltaString">Prov</Provider><Product d:type="cDeltaString">Prod</Product></iBlueprintLibrary-cBlueprintSetID></BlueprintSetID><BlueprintID d:type="cDeltaString">Scenery/Old.bin</BlueprintID></iBlueprintLibrary-cAbsoluteBlueprintID></SceneryRenderBlueprint></root>"#,
            )
            .unwrap();
        zip.finish().unwrap();
    }
    let assets = temp.path().join("Assets");
    std::fs::create_dir_all(assets.join("Prov2/Prod2/Scenery")).unwrap();
    std::fs::write(
        assets.join("Prov2/Prod2/Scenery/New.bin"),
        valid_scenery_bin(),
    )
    .unwrap();

    let uses = [crate::common::domain::AssetUse {
        source_file: crate::common::domain::RouteFile::Archive {
            archive: archive.clone(),
            name: "Scenery/Grass.xml".to_owned(),
            stamp: None,
        },
        tile: "тайл X=+000000 Z=+000000".to_owned(),
        tile_kind: crate::common::domain::RouteFile::Archive {
            archive: archive.clone(),
            name: "Scenery/Grass.xml".to_owned(),
            stamp: None,
        }
        .tile_kind(),
        kind: crate::common::domain::AssetKind::Scenery,
        count: 1,
        tile_search: "тайл X=+000000 Z=+000000".to_lowercase(),
        source_file_search: "Scenery/Grass.xml".to_lowercase(),
    }];

    let report = super::replace_missing_asset(
        route,
        &assets,
        "Prov/Prod/Scenery/Old.bin",
        &assets.join("Prov2/Prod2/Scenery/New.bin"),
        &uses,
        &super::ReplacementProgress::new(&|_| {}),
    )
    .expect("замена ассета в архиве должна проходить");

    assert_eq!(report.replaced_files, 1);
    // Изменённый файл лежит рядом с архивом: игра прочитает его вместо
    // записи внутри архива.
    let installed = route.join("Scenery/Grass.xml");
    assert!(
        installed.is_file(),
        "изменённый файл должен лежать рядом с архивом"
    );
    let contents = std::fs::read_to_string(&installed).unwrap();
    assert!(
        contents.contains(r"Scenery\New.xml"),
        "ссылка в файле должна вести на новый ассет: {contents}"
    );
}

/// Пути, отличающиеся только регистром, — это один и тот же ассет: игра
/// регистр не различает.
#[test]
fn assets_with_different_case_are_the_same_asset() {
    assert_eq!(
        super::asset_key("RSSLO_Routes/Wien/Scenery/Grass/Grass_Mix_06.bin"),
        super::asset_key("RSSLO_Routes/wien/scenery/grass/grass_mix_06.bin")
    );
}

/// Ссылки, отличающиеся регистром, попадают в один ассет: игра читает
/// пути без учёта регистра.
#[test]
fn merges_assets_referenced_with_different_case() {
    let temp = tempfile::tempdir().unwrap();
    let route = temp.path();
    std::fs::create_dir_all(route.join("Scenery")).unwrap();
    for (name, folder) in [("a.xml", "Scenery"), ("b.xml", "scenery")] {
        let xml = format!(
            "<root xmlns:d=\"http://schemas.microsoft.com/ado/2007/08/dataservices\"><SceneryRenderBlueprint><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID><Provider d:type=\"cDeltaString\">Prov</Provider><Product d:type=\"cDeltaString\">Prod</Product></iBlueprintLibrary-cBlueprintSetID></BlueprintSetID><BlueprintID d:type=\"cDeltaString\">{folder}/Grass.bin</BlueprintID></iBlueprintLibrary-cAbsoluteBlueprintID></SceneryRenderBlueprint></root>"
        );
        std::fs::write(route.join("Scenery").join(name), xml).unwrap();
    }
    let assets = temp.path().join("Assets");
    std::fs::create_dir_all(&assets).unwrap();

    let result = super::check_route(route, &assets, true, 1, |_| {})
        .expect("проверка маршрута должна пройти");

    let scenery: Vec<_> = result
        .asset_inventory
        .iter()
        .filter(|asset| asset.path.to_lowercase().contains("grass.bin"))
        .collect();
    assert_eq!(
        scenery.len(),
        1,
        "ссылки с разным регистром должны попасть в один ассет"
    );
    assert_eq!(
        scenery[0].uses.len(),
        2,
        "оба использования должны попасть в ассет"
    );
}

#[test]
fn excludes_leftover_work_directories_from_route_files() {
    let temp = tempfile::tempdir().unwrap();
    let route = temp.path().join("route");
    std::fs::create_dir_all(route.join("Scenery")).unwrap();
    std::fs::write(route.join("Scenery").join("tile.bin"), b"data").unwrap();
    let leftover = route
        .join("Scenery")
        .join(format!("{TEMP_WORK_DIRECTORY_PREFIX}abcd1234"));
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("source.xml"), b"<route />").unwrap();
    std::fs::write(leftover.join("replacement.bin"), b"data").unwrap();

    let files = collect_route_files(&route, false).unwrap();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("Scenery\\tile.bin") || files[0].ends_with("Scenery/tile.bin"));
    assert_eq!(
        leftover_temporary_work_directories(&route).unwrap(),
        [leftover.display().to_string()]
    );
}

#[test]
fn extracts_locations_for_multiple_asset_references() {
    let xml = r#"
            <Provider>First</Provider><Product>ProductA</Product>
            <BlueprintID>Scenery\first.xml</BlueprintID>
            <Provider>Second</Provider><Product>ProductB</Product>
            <BlueprintID>Networks\second.xml</BlueprintID>
        "#;
    let references = crate::assets::reference::extract_asset_references_with_locations(xml);

    assert_eq!(references.len(), 2);
    assert_eq!(references[0].path, "First/ProductA/Scenery/first.bin");
    assert_eq!(references[1].path, "Second/ProductB/Networks/second.bin");
    assert_eq!(&xml[references[0].provider_range.clone()], "First");
    assert_eq!(&xml[references[1].product_range.clone()], "ProductB");
}

#[test]
fn extracts_references_from_wrapped_absolute_blueprint_blocks() {
    let xml = r#"
            <BlueprintID>
                <iBlueprintLibrary-cAbsoluteBlueprintID>
                    <BlueprintSetID>
                        <iBlueprintLibrary-cBlueprintSetID>
                            <Provider d:type="cDeltaString">JustTrains</Provider>
                            <Product d:type="cDeltaString">CommonLibrary</Product>
                        </iBlueprintLibrary-cBlueprintSetID>
                    </BlueprintSetID>
                    <BlueprintID d:type="cDeltaString">Scenery\Clutter\jt_clutter_pipe_low.xml</BlueprintID>
                </iBlueprintLibrary-cAbsoluteBlueprintID>
            </BlueprintID>
        "#;
    let references = crate::assets::reference::extract_asset_references_with_locations(xml);

    assert_eq!(references.len(), 1);
    assert_eq!(
        references[0].path,
        "JustTrains/CommonLibrary/Scenery/Clutter/jt_clutter_pipe_low.bin"
    );
    assert_eq!(&xml[references[0].provider_range.clone()], "JustTrains");
    assert_eq!(&xml[references[0].product_range.clone()], "CommonLibrary");
    assert_eq!(
        &xml[references[0].blueprint_range.clone()],
        r"Scenery\Clutter\jt_clutter_pipe_low.xml"
    );
}

#[test]
fn empty_reskin_block_does_not_hide_the_next_object_reference() {
    let xml = r#"
            <cDynamicEntity>
                <BlueprintID>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID>
                            <iBlueprintLibrary-cBlueprintSetID>
                                <Provider d:type="cDeltaString">First</Provider>
                                <Product d:type="cDeltaString">ProductA</Product>
                            </iBlueprintLibrary-cBlueprintSetID>
                        </BlueprintSetID>
                        <BlueprintID d:type="cDeltaString">Scenery\first.xml</BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </BlueprintID>
                <ReskinBlueprintID>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID>
                            <iBlueprintLibrary-cBlueprintSetID>
                                <Provider d:type="cDeltaString"></Provider>
                                <Product d:type="cDeltaString"></Product>
                            </iBlueprintLibrary-cBlueprintSetID>
                        </BlueprintSetID>
                        <BlueprintID d:type="cDeltaString"></BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </ReskinBlueprintID>
            </cDynamicEntity>
            <cDynamicEntity>
                <BlueprintID>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID>
                            <iBlueprintLibrary-cBlueprintSetID>
                                <Provider d:type="cDeltaString">Second</Provider>
                                <Product d:type="cDeltaString">ProductB</Product>
                            </iBlueprintLibrary-cBlueprintSetID>
                        </BlueprintSetID>
                        <BlueprintID d:type="cDeltaString">Networks\second.xml</BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </BlueprintID>
                <ReskinBlueprintID>
                    <iBlueprintLibrary-cAbsoluteBlueprintID>
                        <BlueprintSetID>
                            <iBlueprintLibrary-cBlueprintSetID>
                                <Provider d:type="cDeltaString"></Provider>
                                <Product d:type="cDeltaString"></Product>
                            </iBlueprintLibrary-cBlueprintSetID>
                        </BlueprintSetID>
                        <BlueprintID d:type="cDeltaString"></BlueprintID>
                    </iBlueprintLibrary-cAbsoluteBlueprintID>
                </ReskinBlueprintID>
            </cDynamicEntity>
        "#;
    let references = crate::assets::reference::extract_asset_references_with_locations(xml);

    assert_eq!(references.len(), 2);
    assert_eq!(references[0].path, "First/ProductA/Scenery/first.bin");
    assert_eq!(references[1].path, "Second/ProductB/Networks/second.bin");
}

#[test]
fn detects_asset_paths_encoded_as_numeric_xml_entities() {
    let xml = r#"
            <Provider>RWAustria_3</Provider>
            <Product>Marchegger_Ostbahn</Product>
            <BlueprintID>Marchegg\Bruecke Fu&#223;ganger 5.xml</BlueprintID>
        "#;
    let references = crate::assets::reference::extract_asset_references_with_locations(xml);

    assert_eq!(references.len(), 1);
    assert_eq!(
        references[0].path,
        "RWAustria_3/Marchegger_Ostbahn/Marchegg/Bruecke Fußganger 5.bin"
    );
    assert!(crate::common::translit::has_umlauts(&references[0].path));
}

/// Файл без `BlueprintID` не конвертируется: ссылок в нём быть не может.
#[test]
fn skips_bin_files_without_blueprint_marker() {
    let temp = tempfile::tempdir().unwrap();
    let without_marker = temp.path().join("plain.bin");
    std::fs::write(&without_marker, b"SERZ\x00\x00\x01\x00some payload").unwrap();
    let with_marker = temp.path().join("with.bin");
    std::fs::write(&with_marker, b"SERZ\x00\x00\x01\x00BlueprintID payload").unwrap();

    assert!(!super::may_contain_asset_reference(&without_marker));
    assert!(super::may_contain_asset_reference(&with_marker));
}

#[test]
fn extracts_tile_coordinates_from_route_file_names() {
    let route = Path::new(r"C:\Routes\RouteA");
    let source = route.join("Scenery").join("+000012-000034.bin");
    assert_eq!(
        crate::assets::reference::route_tile_label(
            route,
            &crate::common::domain::RouteFile::Path(source.clone())
        ),
        "+000012-000034"
    );
}

#[test]
fn detects_geometry_and_texture_references_in_asset_xml() {
    let xml = r#"
            <GeometryID d:type="cDeltaString">RailVehicles\Brücke.GeoPcDx</GeometryID>
            <Texture d:type="cDeltaString">Textures\Bäume.TgPcDx</Texture>
        "#;
    let references = referenced_geometry_paths(xml);

    assert_eq!(references.len(), 2);
    assert_eq!(references[0].0.to_text(), r"RailVehicles\Brücke.GeoPcDx");
    assert_eq!(references[1].0.to_text(), r"Textures\Bäume.TgPcDx");
}

fn valid_scenery_bin() -> Vec<u8> {
    use crate::common::serz::{SerzNode, encode_binary_tree};
    let (root, preamble) = SerzNode::from_xml_str(
        "<cBlueprintLoader><Blueprint><cSceneryBlueprint/></Blueprint></cBlueprintLoader>",
    )
    .unwrap();
    encode_binary_tree(&root, preamble.as_ref()).unwrap()
}

pub(crate) fn copy_route(src: &Path, ignore_scenarios: bool) -> tempfile::TempDir {
    use std::fs;
    let copy = tempfile::tempdir().unwrap();
    let mut files = collect_route_files(src, ignore_scenarios).unwrap();
    files.extend(
        fs::read_dir(src)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("ap"))),
    );
    for f in files {
        let dest = copy.path().join(f.strip_prefix(src).unwrap());
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(&f, dest).unwrap();
    }
    copy
}

#[test]
#[ignore = "requires local RailWorks routes and assets"]
fn benchmark_route_copies() {
    use super::*;
    use std::time::Instant;
    let rw = Path::new(r"X:\SteamLibrary\steamapps\common\RailWorks");
    let assets = rw.join("Assets");
    for id in [
        "dd224baa-f5f7-46b9-a5f2-5aa2f1a74e8c",
        "8378d7b6-30ad-4c29-a5ac-16d3c2b26ff7",
        "00000042-0000-0000-0000-000000002014",
    ] {
        let copy = copy_route(&rw.join("Content/Routes").join(id), true);
        let r = copy.path();
        let mut last = None;
        for i in 0..3 {
            let t = Instant::now();
            let c = check_route(r, &assets, true, 8, |_| {}).unwrap();
            let sig = c
                .asset_inventory
                .iter()
                .map(|a| (a.path.clone(), a.usage_count, a.missing))
                .collect::<Vec<_>>();
            println!(
                "PROBE {id} {i} {:?} inventory={} missing={} errors={} issues={}",
                t.elapsed(),
                sig.len(),
                c.missing_assets.len(),
                c.conversion_errors.len(),
                c.structure_issues.len()
            );
            assert!(c.conversion_errors.is_empty(), "{:?}", c.conversion_errors);
            assert!(c.structure_issues.is_empty(), "{:?}", c.structure_issues);
            if let Some(prev) = last {
                assert_eq!(sig, prev);
            }
            last = Some(sig);
            if i != 2 {
                continue;
            }
            let mut candidates = c.asset_inventory.iter().filter(|a| {
                a.path.to_lowercase().contains("/scenery/")
                    && assets.join(&a.path).exists()
                    && a.uses.iter().all(|u| {
                        u.source_file_search.contains("scenery")
                            && u.source_file_search.ends_with(".bin")
                    })
            });
            let new = candidates
                .clone()
                .find(|a| {
                    blueprint_type(&std::fs::read(assets.join(&a.path)).unwrap()).as_deref()
                        == Ok("cSceneryBlueprint")
                })
                .unwrap();
            let old = candidates
                .find(|a| a.path != new.path && a.uses.len() <= 5)
                .unwrap();
            let archived = old
                .uses
                .iter()
                .filter(|u| {
                    matches!(
                        u.source_file,
                        crate::common::domain::RouteFile::Archive { .. }
                    )
                })
                .count();
            println!("PROBE source {} archive usages={archived}", old.path);
            let start = Instant::now();
            let out = replace_missing_asset(
                r,
                &assets,
                &old.path,
                &assets.join(&new.path),
                &old.uses,
                &super::ReplacementProgress::new(&|_| {}),
            )
            .unwrap();
            println!(
                "PROBE real replace {:?} expected={} result={:?}",
                start.elapsed(),
                old.usage_count,
                (out.replaced_instances, out.replaced_files)
            );
            assert_eq!(out.replaced_instances, old.usage_count);
            let after = check_route(r, &assets, true, 8, |_| {}).unwrap();
            assert!(after.conversion_errors.is_empty());
            let mut expected = last.as_ref().unwrap().clone();
            expected.retain(|(path, _, _)| path != &old.path);
            expected.iter_mut().find(|a| a.0 == new.path).unwrap().1 += old.usage_count;
            let actual = after
                .asset_inventory
                .iter()
                .map(|a| (a.path.clone(), a.usage_count, a.missing))
                .collect::<Vec<_>>();
            assert!(
                actual == expected,
                "Unexpected changes after replacement of {}",
                old.path
            );
        }
    }
}

fn route_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let route = dir.path().join("Route");
    let assets = dir.path().join("Assets");
    std::fs::create_dir_all(route.join("Scenery")).unwrap();
    std::fs::write(route.join("RouteProperties.xml"), "<cRouteProperties/>").unwrap();
    std::fs::create_dir_all(assets.join("Q/Y")).unwrap();
    std::fs::write(assets.join("Q/Y/new.bin"), valid_scenery_bin()).unwrap();
    (dir, route, assets)
}

const BARE: &str = r#"<Provider d:type="cDeltaString">P</Provider><Product d:type="cDeltaString">X</Product><BlueprintID d:type="cDeltaString">a.xml</BlueprintID>"#;
fn document(body: &str) -> String {
    format!(r#"<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta">{body}</Root>"#)
}
fn tiny_bin() -> Vec<u8> {
    use crate::common::serz::{SerzNode, encode_binary_tree};
    let (root, preamble) = SerzNode::from_xml_str(&document(BARE)).unwrap();
    let bytes = encode_binary_tree(&root, preamble.as_ref()).unwrap();
    assert!(bytes.len() < 256);
    bytes
}
fn archive(path: &Path, entries: &[(&str, &[u8])]) {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for &(name, bytes) in entries {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn scans_and_replaces_short_unwrapped_serz_on_disk_and_in_archive() {
    let (_tmp, r, a) = route_fixture();
    std::fs::write(r.join("Scenery/a.bin"), tiny_bin()).unwrap();
    archive(&r.join("MainContent.ap"), &[("Scenery/b.bin", &tiny_bin())]);
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    assert_eq!(old.usage_count, 2);
    let result = super::replace_missing_asset(
        &r,
        &a,
        &old.path,
        &a.join("Q/Y/new.bin"),
        &old.uses,
        &super::ReplacementProgress::new(&|_| {}),
    )
    .unwrap();
    assert_eq!((result.replaced_instances, result.replaced_files), (2, 2));
    let after = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    assert_eq!(after.asset_inventory.len(), 1);
    assert_eq!(after.asset_inventory[0].usage_count, 2);
    assert_eq!(after.asset_inventory[0].path, "Q/Y/new.bin");
}

#[test]
fn archived_track_tiles_are_protected_and_count_as_route_files() {
    let (_tmp, r, a) = route_fixture();
    let tile = "Networks/Track Tiles/+000000+000000.bin";
    archive(
        &r.join("MainContent.ap"),
        &[(tile, &tiny_bin()), ("RouteProperties.xml", b"<root/>")],
    );
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    assert!(c.structure_issues.is_empty(), "{:?}", c.structure_issues);
    let old = &c.asset_inventory[0];
    assert!(!super::is_safe_for_global_replacement(&old.path, &old.uses));
    assert!(
        super::replace_missing_asset(
            &r,
            &a,
            &old.path,
            &a.join("Q/Y/new.bin"),
            &old.uses,
            &super::ReplacementProgress::new(&|_| {})
        )
        .is_err()
    );
    assert!(!r.join(tile).exists());
}

#[test]
fn malformed_replacement_and_stale_counts_leave_all_tiles_untouched() {
    let (_tmp, r, a) = route_fixture();
    let file = r.join("Scenery/a.xml");
    let other = r.join("Scenery/b.xml");
    for f in [&file, &other] {
        std::fs::write(f, document(BARE)).unwrap();
    }
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    let new = a.join("Q/Y/new.bin");
    let replace = || {
        super::replace_missing_asset(
            &r,
            &a,
            &old.path,
            &new,
            &old.uses,
            &super::ReplacementProgress::new(&|_| {}),
        )
    };
    std::fs::write(&new, b"SERZbroken").unwrap();
    assert!(replace().is_err());
    std::fs::write(&new, valid_scenery_bin()).unwrap();
    std::fs::write(&other, document(&BARE.repeat(2))).unwrap();
    assert!(replace().is_err());
    assert_eq!(std::fs::read_to_string(file).unwrap(), document(BARE));
    assert_eq!(
        std::fs::read_to_string(other).unwrap(),
        document(&BARE.repeat(2))
    );
    assert_eq!(std::fs::read_dir(r.join("Scenery")).unwrap().count(), 2);
}

#[test]
fn xml_ignores_comments_cdata_and_closed_vehicle_context() {
    let (_tmp, r, a) = route_fixture();
    let body = format!(
        "<!--{BARE}--><![CDATA[{BARE}]]><iRailVehicleBlueprint>{BARE}</iRailVehicleBlueprint>{BARE}"
    );
    std::fs::write(r.join("Scenery/t.xml"), document(&body)).unwrap();
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    assert_eq!(c.asset_inventory.len(), 1);
    assert_eq!(c.asset_inventory[0].usage_count, 1);
    let old = &c.asset_inventory[0];
    super::replace_missing_asset(
        &r,
        &a,
        &old.path,
        &a.join("Q/Y/new.bin"),
        &old.uses,
        &super::ReplacementProgress::new(&|_| {}),
    )
    .unwrap();
    let edited = std::fs::read_to_string(r.join("Scenery/t.xml")).unwrap();
    assert_eq!(edited.matches(BARE).count(), 3);
    assert_eq!(edited.matches("new.xml").count(), 1);
}

#[test]
fn replaces_unicode_case_variants_in_both_utf16_byte_orders() {
    for le in [true, false] {
        let (_tmp, r, a) = route_fixture();
        let file = r.join("Scenery/a.xml");
        let body = format!(
            "{}{}",
            BARE.replace("a.xml", "Ä.xml"),
            BARE.replace("a.xml", "ä.xml")
        );
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>{}",
            document(&body)
        );
        let data: Vec<_> = std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() })
            .collect();
        std::fs::write(&file, &data).unwrap();
        let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
        let old = &c.asset_inventory[0];
        let result = super::replace_missing_asset(
            &r,
            &a,
            &old.path,
            &a.join("Q/Y/new.bin"),
            &old.uses,
            &super::ReplacementProgress::new(&|_| {}),
        )
        .unwrap();
        assert_eq!(result.replaced_instances, 2);
        let after = std::fs::read(file).unwrap();
        assert_eq!(after[..2], data[..2]);
        assert_eq!(
            crate::routes::decode_xml_bytes(&after)
                .matches("new.xml")
                .count(),
            2
        );
    }
}

#[test]
fn archive_selection_never_overwrites_or_extracts_assets() {
    let (_tmp, r, a) = route_fixture();
    let f = r.join("Scenery/a.bin");
    std::fs::write(&f, tiny_bin()).unwrap();
    let ap = a.join("Q/Y/assets.ap");
    archive(
        &ap,
        &[
            ("new.bin", &valid_scenery_bin()),
            ("another.bin", &valid_scenery_bin()),
        ],
    );
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    let existing = a.join("Q/Y/new.bin");
    std::fs::write(&existing, b"custom").unwrap();
    assert!(crate::common::archive::extract_archive_member(&ap, "new.bin", &existing).is_err());
    assert!(
        super::replace_from_archive(
            &r,
            &a,
            &old.path,
            &ap,
            "new.bin",
            &old.uses,
            &super::ReplacementProgress::new(&|_| {})
        )
        .is_err()
    );
    assert_eq!(std::fs::read(existing).unwrap(), b"custom");
    super::replace_from_archive(
        &r,
        &a,
        &old.path,
        &ap,
        "another.bin",
        &old.uses,
        &super::ReplacementProgress::new(&|_| {}),
    )
    .unwrap();
    assert!(!a.join("Q/Y/another.bin").exists());
    let after = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    assert!(after.missing_assets.is_empty());
    assert_eq!(after.asset_inventory[0].path, "Q/Y/another.bin");
    archive(&ap, &[("x.bin", b"123")]);
    assert_eq!(
        super::check_route(&r, &a, true, 2, |_| {})
            .unwrap()
            .missing_assets
            .len(),
        1
    );
}

#[test]
fn preload_preserves_encoding_comments_ids_and_existing_pairs() {
    let text=r#"<?xml version="1.0" encoding="UTF-16"?>
<cRouteProperties xmlns:d="http://www.kuju.com/TnT/2003/Delta" d:id="1">
    <!-- <RBlueprintSetPreLoad/> -->
    <RBlueprintSetPreLoad>
        <iBlueprintLibrary-cBlueprintSetID d:id="2"><Provider>P</Provider><Product>X</Product></iBlueprintLibrary-cBlueprintSetID>
    </RBlueprintSetPreLoad>
    <AuthoredLanguage>en</AuthoredLanguage>
</cRouteProperties>"#.replace('\n',"\r\n");
    for le in [false, true] {
        let bytes: Vec<_> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() })
            .collect();
        assert!(super::preload::add(&bytes, "p", "x").unwrap().is_none());
        let next = super::preload::add(&bytes, "P", "Ä & B").unwrap().unwrap();
        assert_eq!(&bytes[..2], &next[..2]);
        let xml = crate::routes::decode_xml_bytes(&next);
        assert!(xml.contains("d:id=\"3\""));
        assert!(xml.contains("Ä &amp; B"));
        assert!(xml.contains("<!-- <RBlueprintSetPreLoad/> -->"));
        assert!(!xml.replace("\r\n", "").contains('\n'));
        assert_eq!(super::preload::pairs(&xml).unwrap().len(), 2);
        assert!(super::preload::add(&next, "P", "ä & b").unwrap().is_none());
    }
}

#[test]
fn preload_merges_with_replacement_in_properties() {
    let (_tmp, r, a) = route_fixture();
    let properties = r.join("RouteProperties.xml");
    let original = document(BARE).replace("Root", "cRouteProperties");
    std::fs::write(&properties, &original).unwrap();
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    let report = super::replace_missing_asset(
        &r,
        &a,
        &old.path,
        &a.join("Q/Y/new.bin"),
        &old.uses,
        &super::ReplacementProgress::new(&|_| {}),
    )
    .unwrap();
    assert_eq!((report.replaced_files, report.backups.len()), (1, 1));
    assert_eq!(
        std::fs::read_to_string(&report.backups[0]).unwrap(),
        original
    );
    let result = std::fs::read_to_string(properties).unwrap();
    assert!(result.contains("new.xml"));
    assert!(report.preload_added);
    assert!(
        super::preload::pairs(&result)
            .unwrap()
            .contains(&("Q".into(), "Y".into()))
    );
}

#[test]
fn preload_in_archive_rolls_back_with_tile_and_keeps_archive_intact() {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path().join("Route");
    let a = dir.path().join("Assets");
    std::fs::create_dir_all(r.join("Scenery")).unwrap();
    std::fs::create_dir_all(a.join("Q/Y")).unwrap();
    std::fs::write(a.join("Q/Y/new.bin"), valid_scenery_bin()).unwrap();
    let ap = r.join("MainContent.ap");
    archive(
        &ap,
        &[
            (
                "RouteProperties.xml",
                b"<cRouteProperties><RBlueprintSetPreLoad/></cRouteProperties>",
            ),
            ("Scenery/a.bin", &tiny_bin()),
        ],
    );
    let original = std::fs::read(&ap).unwrap();
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    let replace = || {
        super::replace_missing_asset(
            &r,
            &a,
            &old.path,
            &a.join("Q/Y/new.bin"),
            &old.uses,
            &super::ReplacementProgress::new(&|_| {}),
        )
    };
    let conflict = r.join("Scenery/a.bin");
    std::fs::write(&conflict, b"edited").unwrap();
    assert!(replace().is_err());
    assert!(!r.join("RouteProperties.xml").exists());
    assert_eq!(std::fs::read(&conflict).unwrap(), b"edited");
    std::fs::remove_file(conflict).unwrap();
    let report = replace().unwrap();
    assert_eq!(report.replaced_files, 1);
    assert!(report.preload_added && report.backups.is_empty());
    assert!(r.join("RouteProperties.xml").is_file());
    assert_eq!(original, std::fs::read(ap).unwrap());
    assert!(
        super::check_route(&r, &a, true, 2, |_| {})
            .unwrap()
            .route_properties_warnings
            .is_empty()
    );
}

#[test]
fn invalid_properties_abort_before_any_write() {
    let (_tmp, r, a) = route_fixture();
    let tile = r.join("Scenery/a.bin");
    std::fs::write(&tile, tiny_bin()).unwrap();
    std::fs::write(r.join("RouteProperties.xml"), "<cRouteProperties>").unwrap();
    let c = super::check_route(&r, &a, true, 2, |_| {}).unwrap();
    let old = &c.asset_inventory[0];
    assert!(
        super::replace_missing_asset(
            &r,
            &a,
            &old.path,
            &a.join("Q/Y/new.bin"),
            &old.uses,
            &super::ReplacementProgress::new(&|_| {})
        )
        .is_err()
    );
    assert_eq!(std::fs::read(tile).unwrap(), tiny_bin());
    assert!(!r.join("RouteProperties.xml.bak1").exists());
}

#[test]
fn missing_products_batch_preserves_edits_and_makes_one_backup() {
    let (_tmp, route, assets) = route_fixture();
    std::fs::write(route.join("Scenery/a.bin"), tiny_bin()).unwrap();
    let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
    assert_eq!(check.route_properties_warnings, [("P".into(), "X".into())]);
    let path = route.join("RouteProperties.xml");
    let original =
        "\u{feff}<cRouteProperties><!--edited--><RBlueprintSetPreLoad/></cRouteProperties>";
    std::fs::write(&path, original).unwrap();
    let mut pairs = check.route_properties_warnings;
    pairs.push(("p".into(), "x".into()));
    pairs.push(("Other".into(), "A & B".into()));
    assert_eq!(super::add_missing_products(&route, &pairs).unwrap(), 2);
    assert_eq!(
        std::fs::read_to_string(route.join("RouteProperties.xml.bak1")).unwrap(),
        original
    );
    let xml = std::fs::read_to_string(&path).unwrap();
    assert!(xml.starts_with("\u{feff}<cRouteProperties><!--edited-->"));
    assert!(xml.contains("d:id=\"1\"") && xml.contains("d:id=\"2\""));
    assert!(xml.contains("A &amp; B"));
    assert_eq!(super::add_missing_products(&route, &pairs).unwrap(), 0);
    assert!(!route.join("RouteProperties.xml.bak2").exists());
    assert!(
        super::check_route(&route, &assets, true, 2, |_| {})
            .unwrap()
            .route_properties_warnings
            .is_empty()
    );
}

#[test]
fn missing_products_create_loose_override_only() {
    let (_tmp, route, assets) = route_fixture();
    std::fs::remove_file(route.join("RouteProperties.xml")).unwrap();
    let ap = route.join("MainContent.ap");
    archive(
        &ap,
        &[
            ("RouteProperties.xml", b"<cRouteProperties/>"),
            ("Scenery/a.bin", &tiny_bin()),
        ],
    );
    let bytes = std::fs::read(&ap).unwrap();
    let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
    assert_eq!(
        super::add_missing_products(&route, &check.route_properties_warnings).unwrap(),
        1
    );
    assert_eq!(std::fs::read(ap).unwrap(), bytes);
    assert!(route.join("RouteProperties.xml").is_file());
    assert!(
        super::check_route(&route, &assets, true, 2, |_| {})
            .unwrap()
            .route_properties_warnings
            .is_empty()
    );
}

#[test]
fn broken_properties_report_issue_without_false_warnings_or_writes() {
    let (_tmp, route, assets) = route_fixture();
    std::fs::write(route.join("Scenery/a.bin"), tiny_bin()).unwrap();
    let path = route.join("RouteProperties.xml");
    for xml in [
        "<cRouteProperties>",
        "<root/>",
        "<cRouteProperties><RBlueprintSetPreLoad/><RBlueprintSetPreLoad/></cRouteProperties>",
    ] {
        std::fs::write(&path, xml).unwrap();
        let check = super::check_route(&route, &assets, true, 2, |_| {}).unwrap();
        assert!(check.route_properties_warnings.is_empty());
        assert!(
            check
                .structure_issues
                .iter()
                .any(|e| e.contains("RouteProperties.xml"))
        );
        assert!(super::add_missing_products(&route, &[("P".into(), "X".into())]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), xml);
        assert!(!route.join("RouteProperties.xml.bak1").exists());
    }
}
