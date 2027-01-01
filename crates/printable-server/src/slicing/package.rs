//! Bounded reads from sliced 3MF packages: plate thumbnails and the project
//! settings that record printer, process and filament choices.

use std::{fs::File, io::Read, path::Path};

use quick_xml::{Reader, events::Event};
use serde::Serialize;
use serde_json::Value;
use zip::ZipArchive;

use crate::{error::ToolError, nozzle::Nozzle};

const MAX_ENTRIES: usize = 100_000;
const MAX_SETTINGS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILAMENTS: usize = 64;
pub const MAX_THUMBNAIL_BYTES: u64 = 16 * 1024 * 1024;
const SETTINGS_ENTRY: &str = "Metadata/project_settings.config";
const SLICE_INFO_ENTRY: &str = "Metadata/slice_info.config";

/// Facts read from a sliced package without trusting its sizes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PackageFacts {
    /// Plates that have sliced toolpaths (`Metadata/plate_N.gcode`).
    pub plates: Vec<u32>,
    /// Plates that have a full-size thumbnail (`Metadata/plate_N.png`).
    pub thumbnails: Vec<u32>,
    pub printer_profile: Option<String>,
    pub process_profile: Option<String>,
    pub filaments: Vec<PackageFilament>,
    /// True when the package listed more filament slots than are reported.
    pub filaments_truncated: bool,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct PackageFilament {
    pub profile: Option<String>,
    pub filament_type: Option<String>,
    /// `#RRGGBB` or `#RRGGBBAA`; other values are not reported.
    pub colour: Option<String>,
}

fn invalid(message: &str) -> ToolError {
    ToolError::Validation(format!("sliced 3MF package {message}"))
}

pub(super) fn open(path: &Path) -> Result<ZipArchive<File>, ToolError> {
    let archive = ZipArchive::new(File::open(path)?)
        .map_err(|error| invalid(&format!("cannot be read: {error}")))?;
    if archive.len() > MAX_ENTRIES {
        return Err(invalid("has too many entries"));
    }
    Ok(archive)
}

fn plate_number(name: &str, suffix: &str) -> Option<u32> {
    name.strip_prefix("Metadata/plate_")?
        .strip_suffix(suffix)?
        .parse()
        .ok()
        .filter(|plate| *plate > 0)
}

/// Read one entry, refusing both a declared and an actual size above `max`.
fn read_entry(archive: &mut ZipArchive<File>, name: &str, max: u64) -> Result<Vec<u8>, ToolError> {
    let mut entry = archive
        .by_name(name)
        .map_err(|error| invalid(&format!("entry {name} cannot be read: {error}")))?;
    if entry.size() > max {
        return Err(invalid(&format!("entry {name} exceeds {max} bytes")));
    }
    let mut bytes = Vec::new();
    (&mut entry).take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid(&format!("entry {name} exceeds {max} bytes")));
    }
    Ok(bytes)
}

/// Orca appends a nominal tower rectangle after the object rectangles. This
/// metadata can omit ribs, supports and higher layers. Never use it to pass a check.
pub(super) fn first_layer_bounds(archive: &mut ZipArchive<File>, plate: u32) -> Option<Value> {
    let entry = format!("Metadata/plate_{plate}.json");
    let bytes = read_entry(archive, &entry, MAX_SETTINGS_BYTES).ok()?;
    let data: Value = serde_json::from_slice(&bytes).ok()?;
    let (tower, objects) = data["bbox_objects"].as_array()?.split_last()?;
    if tower["name"] != "wipe_tower" || tower["id"].as_u64()? < 1000 || objects.is_empty() {
        return None;
    }
    let bounds = |item: &Value| {
        let [x, y, right, back]: [f64; 4] = serde_json::from_value(item["bbox"].clone()).ok()?;
        let rect = [x, y, right, back];
        (x < right
            && y < back
            && rect
                .iter()
                .all(|v| v.abs() <= printable_geom::print_collision::MAX_PRINT_COORDINATE_MM))
        .then_some(rect)
    };
    let [x, y, right, back] = bounds(tower)?;
    let mut combined = bounds(&objects[0])?;
    let mut gap = f64::INFINITY;
    for object in objects {
        if object["name"].as_str()? == "wipe_tower"
            || object["id"].as_u64()? == tower["id"].as_u64()?
        {
            return None;
        }
        let [a, b, c, d] = bounds(object)?;
        combined = [
            combined[0].min(a),
            combined[1].min(b),
            combined[2].max(c),
            combined[3].max(d),
        ];
        let dx = (x - c).max(a - right).max(0.);
        let dy = (y - d).max(b - back).max(0.);
        gap = gap.min(dx.hypot(dy));
    }
    Some(serde_json::json!({
        "source":entry, "coordinate_frame":"bed_local", "tower_bbox_mm":[x,y,right,back],
        "combined_object_bbox_mm":combined, "nearest_object_box_gap_mm":gap,
        "scope":"nominal_boxes_only"
    }))
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
        .map(str::to_owned)
}

fn colour(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    let hex = text.strip_prefix('#')?;
    (matches!(hex.len(), 6 | 8) && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| text.to_ascii_uppercase())
}

/// Up to `MAX_FILAMENTS` values, and whether the package listed more.
fn list(settings: &Value, key: &str) -> (Vec<Value>, bool) {
    match &settings[key] {
        Value::Array(values) => (
            values.iter().take(MAX_FILAMENTS).cloned().collect(),
            values.len() > MAX_FILAMENTS,
        ),
        Value::String(_) => (vec![settings[key].clone()], false),
        _ => (Vec::new(), false),
    }
}

pub fn facts(path: &Path) -> Result<PackageFacts, ToolError> {
    let mut archive = open(path)?;
    let mut facts = PackageFacts::default();
    for name in archive.file_names().filter_map(Result::ok) {
        if let Some(plate) = plate_number(&name, ".gcode") {
            facts.plates.push(plate);
        }
        if let Some(plate) = plate_number(&name, ".png") {
            facts.thumbnails.push(plate);
        }
    }
    for plates in [&mut facts.plates, &mut facts.thumbnails] {
        plates.sort_unstable();
        plates.dedup();
    }
    if archive.index_for_name(SETTINGS_ENTRY).is_some() {
        let bytes = read_entry(&mut archive, SETTINGS_ENTRY, MAX_SETTINGS_BYTES)?;
        let settings: Value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("has unreadable project settings"))?;
        facts.printer_profile = text(&settings["printer_settings_id"]);
        facts.process_profile = text(&settings["print_settings_id"]);
        let (profiles, cut_profiles) = list(&settings, "filament_settings_id");
        let (types, cut_types) = list(&settings, "filament_type");
        let (colours, cut_colours) = list(&settings, "filament_colour");
        facts.filaments_truncated = cut_profiles || cut_types || cut_colours;
        let count = profiles.len().max(types.len()).max(colours.len());
        facts.filaments = (0..count)
            .map(|index| PackageFilament {
                profile: profiles.get(index).and_then(text),
                filament_type: types.get(index).and_then(text),
                colour: colours.get(index).and_then(colour),
            })
            .collect();
    }
    Ok(facts)
}

/// Only the effective native bed and nozzle fields needed by collision analysis. Other
/// imported configuration, including printer connection data, stays internal.
pub(super) fn collision_settings(archive: &mut ZipArchive<File>) -> Result<Value, ToolError> {
    let bytes = read_entry(archive, SETTINGS_ENTRY, MAX_SETTINGS_BYTES)?;
    let settings: Value =
        serde_json::from_slice(&bytes).map_err(|_| invalid("has unreadable project settings"))?;
    let configured = |value: &Value| {
        !value.is_null() && !value.as_str().is_some_and(|text| text.trim().is_empty())
    };
    let shared = configured(&settings["bed_exclude_volumes"]);
    let per_extruder = &settings["extruder_bed_exclude_volumes"];
    let per_extruder = per_extruder.as_array().map_or_else(
        || configured(per_extruder),
        |values| values.iter().any(configured),
    );
    let volumes_configured = match settings["bed_exclude_volume_mode"].as_str() {
        Some("per_extruder") => per_extruder,
        Some("shared" | "toolhead_offset") | None => shared,
        _ => shared || per_extruder,
    };
    Ok(serde_json::json!({
        "printer_model":settings["printer_model"].as_str().filter(|s| s.len() <= 128),
        "printable_height":settings["printable_height"],
        "extruder_printable_area":settings["extruder_printable_area"],
        "extruder_printable_height":settings["extruder_printable_height"],
        "nozzle_count":settings["nozzle_diameter"].as_array().map(Vec::len),
        "printable_area":settings["printable_area"],
        "bed_exclude_area":settings["bed_exclude_area"],
        "bed_exclusion_volumes_configured":volumes_configured,
    }))
}

/// The filament-to-nozzle map the package records for each sliced plate. This
/// is what printers and Bambuddy read.
pub(super) fn filament_maps(path: &Path) -> Result<Vec<Vec<Nozzle>>, ToolError> {
    let bytes = read_entry(&mut open(path)?, SLICE_INFO_ENTRY, MAX_SETTINGS_BYTES)?;
    let unreadable = || invalid("has unreadable slice information");
    let mut reader = Reader::from_reader(bytes.as_slice());
    let mut buffer = Vec::new();
    let mut maps = Vec::new();
    loop {
        match reader
            .read_event_into(&mut buffer)
            .map_err(|_| unreadable())?
        {
            Event::Start(element) | Event::Empty(element)
                if element.name().as_ref() == b"metadata" =>
            {
                let attribute = |name: &str| {
                    element
                        .try_get_attribute(name)
                        .ok()
                        .flatten()
                        .map(|a| String::from_utf8_lossy(&a.value).into_owned())
                };
                if attribute("key").as_deref() == Some("filament_maps") {
                    let value = attribute("value").ok_or_else(unreadable)?;
                    let map = value.split_whitespace().map(Nozzle::from_orca);
                    maps.push(map.collect::<Option<_>>().ok_or_else(unreadable)?);
                }
            }
            Event::Eof => return Ok(maps),
            _ => {}
        }
        buffer.clear();
    }
}

/// The full-size thumbnail of one plate, as stored PNG bytes.
pub fn plate_thumbnail(path: &Path, plate: u32) -> Result<Vec<u8>, ToolError> {
    let mut archive = open(path)?;
    let name = format!("Metadata/plate_{plate}.png");
    if plate == 0 || archive.index_for_name(&name).is_none() {
        return Err(invalid(&format!("has no thumbnail for plate {plate}")));
    }
    read_entry(&mut archive, &name, MAX_THUMBNAIL_BYTES)
}

#[cfg(test)]
pub(crate) mod fixture {
    use std::io::Write;

    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    /// Write a small sliced-package fixture with deflate-compressed entries.
    pub fn package(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::from_pixel(width, height, image::Rgb([200, 120, 40]))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &tempfile::TempDir, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join("model.gcode.3mf");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn native_estimates_use_the_nearest_object_on_the_selected_plate() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = json!({"bbox_objects":[
            {"id":1,"name":"left","bbox":[0,0,10,10]},
            {"id":2,"name":"right","bbox":[30,0,40,10]},
            {"id":1000,"name":"wipe_tower","bbox":[13,14,20,20]}
        ]});
        let estimate = |value: &Value| {
            let bytes = serde_json::to_vec(value).unwrap();
            let path = write(
                &dir,
                &fixture::package(&[("Metadata/plate_2.json", &bytes)]),
            );
            let mut archive = open(&path).unwrap();
            assert!(first_layer_bounds(&mut archive, 1).is_none());
            first_layer_bounds(&mut archive, 2)
        };
        let report = estimate(&data).unwrap();
        assert_eq!(report["nearest_object_box_gap_mm"], 5.);
        assert_eq!(report["combined_object_bbox_mm"], json!([0., 0., 40., 10.]));
        data["bbox_objects"][2]["bbox"] = json!([5, 5, 12, 12]);
        assert_eq!(estimate(&data).unwrap()["nearest_object_box_gap_mm"], 0.);
        data["bbox_objects"][1]["name"] = json!("wipe_tower");
        assert!(estimate(&data).is_none());
        data["bbox_objects"][1]["name"] = json!("right");
        data["bbox_objects"][0]["bbox"] = json!([20, 0, 10, 10]);
        assert!(estimate(&data).is_none());
    }

    #[test]
    fn facts_read_plates_thumbnails_profiles_and_colours() {
        let dir = tempfile::tempdir().unwrap();
        let settings = json!({
            "printer_settings_id": "Bambu Lab X1 Carbon 0.4 nozzle",
            "print_settings_id": "0.20mm Standard @BBL X1C",
            "filament_settings_id": ["Bambu PLA Basic @BBL X1C", "Bambu PETG HF @BBL X1C"],
            "filament_type": ["PLA", "PETG"],
            "filament_colour": ["#ff8800", "not a colour"],
        })
        .to_string();
        let thumbnail = fixture::png(4, 3);
        let path = write(
            &dir,
            &fixture::package(&[
                ("Metadata/plate_2.gcode", b"G28"),
                ("Metadata/plate_1.gcode", b"G28"),
                ("Metadata/plate_1.png", &thumbnail),
                ("Metadata/plate_1_small.png", &thumbnail),
                ("Metadata/plate_0.gcode", b"G28"),
                (SETTINGS_ENTRY, settings.as_bytes()),
            ]),
        );
        let facts = facts(&path).unwrap();
        assert_eq!(facts.plates, [1, 2]);
        assert_eq!(facts.thumbnails, [1]);
        assert_eq!(
            facts.printer_profile.as_deref(),
            Some("Bambu Lab X1 Carbon 0.4 nozzle")
        );
        assert_eq!(facts.filaments.len(), 2);
        assert_eq!(facts.filaments[0].colour.as_deref(), Some("#FF8800"));
        assert_eq!(facts.filaments[1].colour, None);
        assert_eq!(facts.filaments[1].filament_type.as_deref(), Some("PETG"));
        assert_eq!(plate_thumbnail(&path, 1).unwrap(), thumbnail);
        assert!(plate_thumbnail(&path, 2).is_err());
        assert!(plate_thumbnail(&path, 0).is_err());
    }

    #[test]
    fn packages_without_settings_and_malformed_packages_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            &fixture::package(&[("Metadata/plate_1.gcode", b"G28")]),
        );
        let facts = facts(&path).unwrap();
        assert_eq!(facts.plates, [1]);
        assert!(facts.filaments.is_empty());
        let path = write(&dir, b"not a zip");
        assert!(super::facts(&path).is_err());
        let path = write(&dir, &fixture::package(&[(SETTINGS_ENTRY, b"{")]));
        assert!(super::facts(&path).is_err());
        let many = json!({"filament_colour": vec!["#FFFFFF"; MAX_FILAMENTS + 1]}).to_string();
        let path = write(
            &dir,
            &fixture::package(&[(SETTINGS_ENTRY, many.as_bytes())]),
        );
        let facts = super::facts(&path).unwrap();
        assert_eq!(facts.filaments.len(), MAX_FILAMENTS);
        assert!(facts.filaments_truncated);
    }

    #[test]
    fn collision_settings_report_active_native_volumes_without_copying_them() {
        let dir = tempfile::tempdir().unwrap();
        for (mode, shared, per_extruder, active) in [
            ("shared", " ", ["ignored", ""], false),
            ("toolhead_offset", "configured", ["", ""], true),
            ("per_extruder", "ignored", [" ", ""], false),
            ("per_extruder", "", ["", "configured"], true),
        ] {
            let settings = json!({"bed_exclude_volume_mode":mode,"bed_exclude_volumes":shared,
                "extruder_bed_exclude_volumes":per_extruder,"bed_exclude_area":["0x0"]});
            let bytes = serde_json::to_vec(&settings).unwrap();
            let path = write(&dir, &fixture::package(&[(SETTINGS_ENTRY, &bytes)]));
            let projected = collision_settings(&mut open(&path).unwrap()).unwrap();
            assert_eq!(projected["bed_exclusion_volumes_configured"], active);
            assert_eq!(projected["bed_exclude_area"], json!(["0x0"]));
            assert!(projected.get("extruder_bed_exclude_volumes").is_none());
        }
    }

    #[test]
    fn oversized_entries_are_refused_without_reading_them_whole() {
        let dir = tempfile::tempdir().unwrap();
        let large = vec![0u8; usize::try_from(MAX_THUMBNAIL_BYTES).unwrap() + 1];
        let path = write(&dir, &fixture::package(&[("Metadata/plate_1.png", &large)]));
        let error = plate_thumbnail(&path, 1).unwrap_err().to_string();
        assert!(error.contains("exceeds"), "{error}");
    }
}
