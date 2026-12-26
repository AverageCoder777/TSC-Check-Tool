//! Opt-in release benchmark. Only copies under a fresh TempDir may be modified.
use crate::assets::{
    ReplacementProgress, ReplacementStage, ReplacementStatus, check_route,
    checker::{ZipCache, read_archive_member_bytes},
    replace_missing_asset,
};
use crate::common::{
    domain::{CheckResult, RouteFile},
    serz::{SerzNode, SerzReader},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
    time::Instant,
};

fn inventory(
    scan: &CheckResult,
    route: &Path,
    remap: Option<(&str, &str)>,
) -> BTreeMap<(String, String), u64> {
    let mut result = BTreeMap::new();
    for a in scan.asset_inventory.iter() {
        let path = match remap {
            Some((old, new)) if a.path.eq_ignore_ascii_case(old) => new,
            _ => &a.path,
        };
        for u in &a.uses {
            let file = u.source_file.route_name(route).unwrap().to_lowercase();
            *result.entry((file, path.to_lowercase())).or_default() += u.count as u64;
        }
    }
    result
}

// Compare the two trees independently of the replacement implementation.
// Allow only the intended path substitutions, never transforms, IDs or other properties.
fn compare_nodes(a: &SerzNode, b: &SerzNode, old: &[&str; 3], new: &[&str; 3]) -> usize {
    match (a, b) {
        (
            SerzNode::Element {
                name,
                id,
                version,
                children,
            },
            SerzNode::Element {
                name: n,
                id: i,
                version: v,
                children: c,
            },
        ) => {
            assert_eq!((name, id, version, children.len()), (n, i, v, c.len()));
            children
                .iter()
                .zip(c)
                .map(|(x, y)| compare_nodes(x, y, old, new))
                .sum()
        }
        (
            SerzNode::Property {
                name,
                type_name,
                value,
                alt_encoding,
            },
            SerzNode::Property {
                name: n,
                type_name: t,
                value: w,
                alt_encoding: e,
            },
        ) if value != w => {
            assert_eq!((name, type_name, alt_encoding), (n, t, e));
            let idx = match name.as_str() {
                "Provider" => 0,
                "Product" => 1,
                "BlueprintID" => 2,
                _ => panic!("Unexpected property change: {name}"),
            };
            let normalize = |s: &str| {
                s.replace('\\', "/")
                    .to_lowercase()
                    .trim_end_matches(".bin")
                    .trim_end_matches(".xml")
                    .to_owned()
            };
            assert_eq!(normalize(value), normalize(old[idx]));
            assert_eq!(normalize(w), normalize(new[idx]));
            usize::from(idx == 2)
        }
        _ => {
            assert_eq!(a, b);
            0
        }
    }
}

fn run(id: &str, old: &str, new: &str, threshold: usize) {
    let rw = std::env::var_os("RAILWORKS_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"X:\SteamLibrary\steamapps\common\RailWorks".into());
    let assets = rw.join("Assets");
    let src = rw.join("Content/Routes").join(id);
    let temp = super::copy_route(&src, true);
    let r = temp.path();
    let scan = || check_route(r, &assets, true, 8, |_| {}).unwrap();
    let initial = scan();
    let asset = initial
        .asset_inventory
        .iter()
        .find(|a| a.path.eq_ignore_ascii_case(old))
        .unwrap();
    let mut files = BTreeMap::new();
    for u in &asset.uses {
        let path = u.source_file.route_name(r).unwrap();
        assert!(
            path.to_lowercase().starts_with("scenery/") && path.to_lowercase().ends_with(".bin")
        );
        files.entry(path).or_insert((&u.source_file, 0usize)).1 += u.count as usize;
    }
    let packed = files
        .values()
        .filter(|(f, _)| matches!(f, RouteFile::Archive { .. }))
        .count();
    println!(
        "MASS start {id} tiles={} archived={packed} placements={} scan_errors={} issues={}",
        files.len(),
        asset.usage_count,
        initial.conversion_errors.len(),
        initial.structure_issues.len()
    );
    assert!(files.len() >= threshold);
    let updates = std::sync::Mutex::new(Vec::new());
    let notify = |p: &ReplacementStatus| updates.lock().unwrap().push(p.clone());
    let replace = || {
        replace_missing_asset(
            r,
            &assets,
            old,
            &assets.join(new),
            &asset.uses,
            &ReplacementProgress::new(&notify),
        )
    };
    let props = r.join("RouteProperties.xml");
    let before = fs::read(&props).ok();
    if packed == files.len() {
        // Simulate a user creating an override after scanning.
        let conflict = r.join(files.keys().next().unwrap());
        fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        fs::write(&conflict, b"keep this edit").unwrap();
        let err = replace()
            .err()
            .expect("Expected a conflict with a loose override");
        assert!(err.contains("Cannot install"), "{err}");
        assert_eq!(fs::read(&conflict).unwrap(), b"keep this edit");
        assert!(
            files
                .keys()
                .all(|k| r.join(k) == conflict || !r.join(k).exists())
        );
        fs::remove_file(conflict).unwrap();
        assert_eq!(fs::read(&props).ok(), before);
        assert!(!r.join("RouteProperties.xml.bak1").exists());
        assert_eq!(
            updates.lock().unwrap().last().unwrap().stage,
            ReplacementStage::RollingBack
        );
        updates.lock().unwrap().clear();
        println!("MASS conflict rollback OK");
    }
    let t = Instant::now();
    let report = replace().unwrap();
    println!(
        "MASS replacement {:?} tiles={} references={} backups={}",
        t.elapsed(),
        report.replaced_files,
        report.replaced_instances,
        report.backups.len()
    );
    assert_eq!(report.replaced_files, files.len());
    assert_eq!(report.replaced_instances, asset.usage_count);
    let extra = usize::from(report.preload_added && before.is_some());
    assert_eq!(report.backups.len(), files.len() - packed + extra);
    if extra == 1 {
        assert_eq!(
            fs::read(r.join("RouteProperties.xml.bak1")).unwrap(),
            before.unwrap()
        );
    } else if !report.preload_added {
        assert_eq!(fs::read(&props).ok(), before);
    }
    let events = updates.into_inner().unwrap();
    let last = events.last().unwrap();
    println!(
        "MASS progress events={} preload_added={} saved={} objects={} backups={}",
        events.len(),
        report.preload_added,
        last.installed,
        last.references,
        last.backups
    );
    assert!(
        events
            .windows(2)
            .all(|p| p[0].fraction() <= p[1].fraction())
    );
    assert_eq!(last.fraction(), 1.0);
    assert_eq!(
        (last.prepared, last.installed, last.references, last.backups),
        (
            files.len(),
            files.len(),
            asset.usage_count,
            report.backups.len()
        )
    );
    for stage in [
        ReplacementStage::Preparing,
        ReplacementStage::Preload,
        ReplacementStage::Installing,
        ReplacementStage::Complete,
    ] {
        assert!(events.iter().any(|e| e.stage == stage));
    }
    let xml = crate::routes::decode_xml_bytes(
        &crate::assets::checker::read_route_properties(r).unwrap().1,
    );
    let mut parts = new.split('/');
    let pair = (
        parts.next().unwrap().to_lowercase(),
        parts.next().unwrap().to_lowercase(),
    );
    assert!(
        crate::assets::preload::pairs(&xml).unwrap()
            .into_iter()
            .any(|(p, x)| (p.to_lowercase(), x.to_lowercase()) == pair)
    );
    let backups = report.backups.iter().collect::<HashSet<_>>();
    let mut zips = ZipCache::new();
    let old_parts = old.splitn(3, '/').collect::<Vec<_>>().try_into().unwrap();
    let new_parts = new.splitn(3, '/').collect::<Vec<_>>().try_into().unwrap();
    let mut total_bytes = 0;
    for (name, (file, count)) in &files {
        let original = match file {
            RouteFile::Path(_) => {
                let bak = r.join(format!("{name}.bak1"));
                assert!(backups.contains(&bak));
                let data = fs::read(src.join(name)).unwrap();
                assert!(fs::read(bak).unwrap() == data, "Wrong backup {name}");
                data
            }
            RouteFile::Archive { archive, name, .. } => {
                read_archive_member_bytes(archive, name, &mut zips).unwrap()
            }
        };
        let changed = fs::read(r.join(name)).unwrap();
        total_bytes += changed.len();
        let (mut a, mut b) = (SerzReader::new(&original), SerzReader::new(&changed));
        let (before, after) = (a.parse().unwrap(), b.parse().unwrap());
        assert_eq!(a.preamble, b.preamble);
        assert_eq!(
            compare_nodes(&before, &after, &old_parts, &new_parts),
            *count,
            "{name}"
        );
    }
    for ap in zips.keys() {
        assert!(fs::read(ap).unwrap() == fs::read(src.join(ap.file_name().unwrap())).unwrap());
    }
    println!(
        "MASS tree validation OK bytes={total_bytes} unchanged_archives={}",
        zips.len()
    );
    let expected = inventory(&initial, r, Some((old, new)));
    for mode in ["cached", "fresh"] {
        if mode == "fresh" {
            fs::rename(crate::assets::cache_path(r), r.join("previous.cache")).unwrap();
        }
        let after = scan();
        assert!(
            inventory(&after, r, None) == expected,
            "Unexpected per-file counts: {mode}"
        );
        assert_eq!(after.conversion_errors, initial.conversion_errors);
        assert_eq!(after.structure_issues, initial.structure_issues);
        assert!(
            after
                .route_properties_warnings
                .iter()
                .all(|w| initial.route_properties_warnings.contains(w))
        );
        assert!(
            !after
                .missing_assets
                .iter()
                .any(|a| a.path.eq_ignore_ascii_case(new))
        );
        println!(
            "MASS {mode} scan OK missing={} preload_warnings={} initial_warnings={}",
            after.missing_assets.len(),
            after.route_properties_warnings.len(),
            initial.route_properties_warnings.len()
        );
    }
    assert!(
        crate::assets::leftover_temporary_work_directories(r)
            .unwrap()
            .is_empty()
    );
}

#[test]
#[ignore = "requires local JT WML Modern 2025"]
fn mass_loose() {
    run(
        "d9bd3cab-67bf-4960-9131-3e5685a01e06",
        "JustTrains/CommonLibrary/Scenery/Vegetation/jt_tree_3d_line.bin",
        "JustTrains/CommonLibrary/Scenery/Vegetation/jt_tree_3d_line_light.bin",
        1000,
    );
}
#[test]
#[ignore = "requires local North London route"]
fn mass_archive() {
    run(
        "00000069-d000-0000-0000-000000002016",
        "DTG/LondonGillingham/Scenery/Vegetation/Tree_Misc_large_Line01.bin",
        "Kuju/RailSimulator/scenery/Vegetation/Tree_Fir_Line_Mid.bin",
        400,
    );
}
