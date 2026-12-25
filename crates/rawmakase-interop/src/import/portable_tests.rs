use super::*;
use crate::camera_data::Metadata;
use crate::camera_profiles::ProfileLibrary;
use crate::presets::PresetLibrary;
use std::io::Write;

fn libraries(data: &Path) -> (Destinations, PresetLibrary) {
    let library = PresetLibrary::in_data_dirs(&[data.to_owned()]);
    let to = Destinations {
        profiles: data.join("camera-profiles"),
        lens_profiles: data.join("lens-profiles"),
        presets: library.destination().unwrap().to_owned(),
    };
    (to, library)
}

fn archive(path: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn a_mixed_archive_keeps_valid_presets_and_deduplicates_looks() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("Portraits.zip");
    let (to, library) = libraries(&tmp.path().join("data"));
    let cube = b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    let template = br#"s = {
        title = "Soft light",
        value = {
            settings = {
                ProcessVersion = "11.0",
                Exposure2012 = 0.5,
                ToneCurvePV2012 = {0, 0, 128, 112, 255, 255},
            },
        },
    }"#;
    archive(
        &pack,
        &[
            ("Warm/A.cube", cube),
            ("Warm/B.cube", cube),
            ("Warm/broken.cube", b"not a LUT"),
            ("Warm/contrast.lrtemplate", template),
            ("../escaped.lrtemplate", template),
        ],
    );
    let run = || {
        import(
            ImportKind::Presets,
            std::slice::from_ref(&pack),
            &to,
            &library,
            &|_| {},
        )
    };
    let summary = run();
    assert_eq!(
        (summary.imported, summary.profiles, summary.failures()),
        (3, 1, 2),
        "{:?}",
        summary.lines()
    );
    let loaded = library.load();
    let presets = &loaded.presets;
    let a = presets.iter().find(|p| p.name == "A").unwrap();
    let b = presets.iter().find(|p| p.name == "B").unwrap();
    assert_eq!(a.group, "Warm");
    let template = presets.iter().find(|p| p.name == "Soft light").unwrap();
    assert_eq!(template.settings["Exposure2012"], "0.5");
    assert!(template.curves.contains_key("ToneCurvePV2012"));
    let profiles = ProfileLibrary::in_dirs(vec![to.profiles.clone()]);
    let rendered = Metadata {
        source: crate::camera_data::Source::Rendered,
        ..Default::default()
    };
    let (looks, errors) = profiles.installed(&rendered);
    assert!(errors.is_empty(), "{errors:?}");
    for preset in [a, b] {
        let recipe = preset
            .apply(
                &Default::default(),
                &rendered,
                &looks,
                None,
                &crate::lens::lensfun::installed::Handle::none(),
            )
            .unwrap();
        assert_eq!(recipe.profile.unwrap().name, "A");
    }
    let retry = run();
    assert_eq!(
        (retry.imported, retry.profiles, retry.already),
        (0, 0, 3),
        "{:?}",
        retry.lines()
    );
}

#[test]
fn capture_one_styles_share_an_icc_and_keep_native_grain() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("Grain.costylepack");
    let (to, library) = libraries(&tmp.path().join("data"));
    let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
    let plain = br#"<SL><E K="Name" V="Plain"/><E K="ICCProfile" V="Fixture.icc"/></SL>"#;
    let grain = br#"<SL><E K="Name" V="Grainy"/><E K="ICCProfile" V="Fixture.icc"/><E K="FilmGrainAmount" V="50"/><E K="FilmGrainGranularity" V="70"/><E K="FilmGrainType" V="2"/></SL>"#;
    archive(
        &pack,
        &[
            ("film/Plain.costyle", plain),
            ("film/Grain.costyle", grain),
            ("film/Fixture.icc", &icc),
        ],
    );
    let wrapped = tmp.path().join("Style pack.zip");
    archive(
        &wrapped,
        &[("Grain.costylepack", &std::fs::read(&pack).unwrap())],
    );
    let summary = import(ImportKind::Presets, &[wrapped], &to, &library, &|_| {});
    assert_eq!(
        (summary.imported, summary.profiles, summary.failures()),
        (2, 1, 0),
        "{:?}",
        summary.lines()
    );
    let loaded = library.load();
    let plain = loaded.presets.iter().find(|p| p.name == "Plain").unwrap();
    let grain = loaded.presets.iter().find(|p| p.name == "Grainy").unwrap();
    assert!(!plain.settings.contains_key("GrainAmount"));
    assert_eq!(
        grain.settings.get("GrainAmount").map(String::as_str),
        Some("50")
    );
    assert_eq!(
        grain.settings.get("GrainSize").map(String::as_str),
        Some("70")
    );
    assert!(
        summary
            .lines()
            .iter()
            .any(|line| line.contains("FilmGrainType"))
    );
}

#[test]
fn a_selected_dng_supplies_develop_controls_without_its_photo_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let (to, library) = libraries(&tmp.path().join("data"));
    let dng = tmp.path().join("My edit.dng");
    let xml = crate::xml::xmpmeta(
        r#"<rdf:Description xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" rdf:about="" crs:HasSettings="True" crs:RawFileName="Private.dng" crs:Exposure2012="0.75" crs:CropLeft="0.2"/>"#,
    );
    let mut bytes = b"II\x2a\0\x08\0\0\0\x01\0".to_vec();
    bytes.extend(700u16.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend((xml.len() as u32).to_le_bytes());
    bytes.extend(26u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(xml.as_bytes());
    std::fs::write(&dng, bytes).unwrap();
    let run = |source| import(ImportKind::Presets, &[source], &to, &library, &|_| {});
    assert_eq!(run(tmp.path().to_owned()).imported, 0);
    let result = run(dng);
    assert_eq!(
        (result.imported, result.failures()),
        (1, 0),
        "{:?}",
        result.lines()
    );
    let loaded = library.load();
    let preset = loaded.presets.iter().find(|p| p.name == "My edit").unwrap();
    assert_eq!(preset.settings["Exposure2012"], "0.75");
    assert!(!preset.settings.contains_key("RawFileName"));
    assert!(!preset.settings.contains_key("CropLeft"));
}

#[test]
fn a_photomator_collection_keeps_its_group_lut_amount_and_grain() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let tmp = tempfile::tempdir().unwrap();
    let (to, library) = libraries(&tmp.path().join("data"));
    let pack = tmp.path().join("Creative.adjustments");
    std::fs::create_dir_all(pack.join("collections")).unwrap();
    std::fs::create_dir_all(pack.join("presets")).unwrap();
    let doc = |body: &str| format!("<plist version=\"1.0\"><dict>{body}</dict></plist>");
    std::fs::write(
        pack.join("Adjustments-LibraryInfo.plist"),
        doc("<key>collections-list</key><array><string>aa</string></array>"),
    )
    .unwrap();
    std::fs::write(pack.join("collections/aa.plist"), doc("<key>name</key><string>Creative looks</string><key>presets-list</key><array><string>bb</string></array>")).unwrap();
    let nodes: Vec<_> = (0..8)
        .flat_map(|i| [i % 2, i / 2 % 2, i / 4])
        .flat_map(|v| (v as f32).to_le_bytes())
        .collect();
    let settings = serde_json::json!([1, {
        "cL": [1, {"E": 1, "a": 0.6, "cL": [1, {"d": 3, "s": 2, "D": STANDARD.encode(nodes), "m": [0., 0., 0.], "M": [1., 1., 1.]}]}],
        "g": [1, {"E": 1, "i": 0.3, "s": 0.5}]
    }]);
    let data = STANDARD.encode(serde_json::to_vec(&settings).unwrap());
    std::fs::write(pack.join("presets/bb.plist"), doc(&format!("<key>name</key><string>Faded</string><key>properties</key><array><dict><key>key</key><string>ColorAdjustmentData</string><key>value</key><data>{data}</data></dict></array>"))).unwrap();
    let result = import(ImportKind::Presets, &[pack], &to, &library, &|_| {});
    assert_eq!(
        (result.imported, result.profiles, result.failures()),
        (1, 1, 0),
        "{:?}",
        result.lines()
    );
    let loaded = library.load();
    let preset = loaded.presets.iter().find(|p| p.name == "Faded").unwrap();
    assert_eq!(preset.group, "Creative looks");
    assert_eq!(preset.settings["GrainAmount"], "30");
    let rendered = Metadata {
        source: crate::camera_data::Source::Rendered,
        ..Default::default()
    };
    let profiles = ProfileLibrary::in_dirs(vec![to.profiles.clone()])
        .snapshot()
        .listed(&rendered);
    let recipe = preset
        .apply(
            &Default::default(),
            &rendered,
            &profiles.profiles,
            None,
            &crate::lens::lensfun::installed::Handle::none(),
        )
        .unwrap();
    assert!((recipe.profile_amount - 0.6).abs() < 0.0001);
}

#[test]
fn spi3d_and_3dl_tables_use_the_same_red_first_grid() {
    let tmp = tempfile::tempdir().unwrap();
    let (to, library) = libraries(&tmp.path().join("data"));
    let spi = tmp.path().join("SPI.spi3d");
    let mesh = tmp.path().join("Mesh.3dl");
    let mut spi_data = String::from("SPILUT 1.0\n3 3\n2 2 2\n");
    let mut mesh_data = String::new();
    for r in 0..2 {
        for g in 0..2 {
            for b in 0..2 {
                spi_data.push_str(&format!("{r} {g} {b} {b} {r} {g}\n"));
                mesh_data.push_str(&format!("{} {} {}\n", b * 255, r * 255, g * 255));
            }
        }
    }
    std::fs::write(&spi, spi_data).unwrap();
    std::fs::write(&mesh, mesh_data).unwrap();
    let result = import(ImportKind::Presets, &[spi, mesh], &to, &library, &|_| {});
    assert_eq!(
        (result.imported, result.profiles, result.failures()),
        (2, 1, 0),
        "{:?}",
        result.lines()
    );
}

#[test]
fn a_chosen_profile_file_is_not_installed_as_a_presets_side_effect() {
    let tmp = tempfile::tempdir().unwrap();
    let (to, library) = libraries(&tmp.path().join("data"));
    let path = tmp.path().join("Camera.dcp");
    std::fs::write(&path, b"dcp fixture").unwrap();
    let result = import(ImportKind::Presets, &[path], &to, &library, &|_| {});
    assert_eq!(result.imported, 0);
    assert_eq!(result.failed[0].1, "Unsupported preset format");
    assert!(!to.profiles.exists());
}
