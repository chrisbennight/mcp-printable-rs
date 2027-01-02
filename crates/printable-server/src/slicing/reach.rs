//! Compare planned nozzle centres with the finished package's print limits.
//! Service travel and the shape of the head are outside this check.

use std::path::Path;

use printable_geom::print_collision::{PathRole, PlannedMove};
use serde::Serialize;
use serde_json::{Value, json};

use super::nozzles;
use crate::nozzle::Nozzle;

#[derive(Serialize)]
struct Reach {
    nozzle: &'static str,
    minimum_mm: [f64; 3],
    maximum_mm: [f64; 3],
    checked_paths: usize,
}

impl Reach {
    fn new(nozzle: &'static str, x: [f64; 2], y: f64, z: f64) -> Self {
        Self {
            nozzle,
            minimum_mm: [x[0], 0., 0.],
            maximum_mm: [x[1], y, z],
            checked_paths: 0,
        }
    }

    // Arc segments include the XY extrema. Z is linear even on a helix.
    fn contains(&self, point: [f64; 3], xy_margin: f64) -> bool {
        (0..3).all(|i| {
            let margin = if i < 2 { xy_margin } else { 0. };
            (self.minimum_mm[i] - margin..=self.maximum_mm[i] + margin).contains(&point[i])
        })
    }
}

// Match the effective OrcaSlicer BBL geometry before applying a known model's
// limits. A custom profile may retain its parent's model name.
fn limits(printer: &Value, model: &str) -> Option<Vec<Reach>> {
    match model {
        "Bambu Lab A1" | "Bambu Lab X1 Carbon" => {
            let (height, setting) = if model == "Bambu Lab A1" {
                (256., "256")
            } else {
                (250., "250")
            };
            (printer["nozzle_count"] == 1
                && printer["printable_area"] == json!(["0x0", "256x0", "256x256", "0x256"])
                && printer["printable_height"] == setting
                && printer["extruder_printable_area"] == json!([])
                && printer["extruder_printable_height"] == json!(["0"]))
            .then(|| vec![Reach::new("single", [0., 256.], 256., height)])
        }
        "Bambu Lab H2D"
            if printer["nozzle_count"] == 2
                && printer["printable_area"] == json!(["0x0", "350x0", "350x320", "0x320"])
                && printer["printable_height"] == "325"
                && printer["extruder_printable_area"]
                    == json!(["0x0,325x0,325x320,0x320", "25x0,350x0,350x320,25x320"])
                && printer["extruder_printable_height"] == json!(["320", "325"]) =>
        {
            Some(vec![
                Reach::new("left", [0., 325.], 320., 320.),
                Reach::new("right", [25., 350.], 320., 325.),
            ])
        }
        _ => None,
    }
}

pub(super) fn analyze(
    source: &Path,
    printer: &Value,
    moves: &[PlannedMove],
    complete: bool,
    mut continue_work: impl FnMut() -> bool,
) -> Value {
    let model = match printer["printer_model"].as_str() {
        Some(name @ ("Bambu Lab A1" | "Bambu Lab X1 Carbon" | "Bambu Lab H2D")) => name,
        _ => {
            return json!({"status":"unsupported","checked_paths":0,"reason":"unknown_printer_model"});
        }
    };
    let Some(mut ranges) = limits(printer, model) else {
        return json!({"status":"unmeasured","printer_model":model,"checked_paths":0,"reason":"unverified_print_limits"});
    };
    let map = if ranges.len() == 2 {
        match nozzles::toolpath_map(source, &mut continue_work) {
            Ok(Some(map)) => map,
            answer => {
                let reason = if continue_work() {
                    "filament_map_unavailable"
                } else {
                    "analysis_interrupted"
                };
                let mut unmeasured = json!({"status":"unmeasured","printer_model":model,
                    "checked_paths":0,"reason":reason});
                if let Err(error) = answer {
                    unmeasured["error"] = json!(error.to_string());
                }
                return unmeasured;
            }
        }
    } else {
        Vec::new()
    };
    let mut finding = None;
    let mut unmapped = 0usize;
    let mut processed = true;
    let mut near_limit = false;
    let mut previous_arc = None;
    for path in moves {
        if !continue_work() {
            processed = false;
            break;
        }
        if path.travel || path.layer == 0 || path.role == PathRole::Other {
            continue;
        }
        // Check each chord while counting the G-code command just once.
        let first = path.arc_error_mm.is_none() || previous_arc != Some(path.source_line);
        previous_arc = path.arc_error_mm.map(|_| path.source_line);
        let index = if ranges.len() == 1 {
            0
        } else {
            match path.material.and_then(|i| map.get(i)) {
                Some(Nozzle::Left) => 0,
                Some(Nozzle::Right) => 1,
                None => {
                    unmapped += usize::from(first);
                    continue;
                }
            }
        };
        let range = &mut ranges[index];
        range.checked_paths += usize::from(first);
        let points = [path.from_mm, path.to_mm];
        let error = path.arc_error_mm.unwrap_or_default();
        if error > 0. && points.iter().any(|p| !range.contains(*p, -error)) {
            near_limit = true;
        }
        if let Some(point) = points.into_iter().find(|p| !range.contains(*p, error))
            && finding.is_none()
        {
            finding = Some(
                json!({"kind":"nozzle_reach","evidence":"planned_nozzle_reach",
                "source_line":path.source_line,"layer":path.layer,"material":path.material,
                "object":path.object,"role":path.role,"component":range.nozzle,"position_mm":point}),
            );
        }
    }
    let checked = ranges.iter().map(|r| r.checked_paths).sum::<usize>();
    let reason = if !processed {
        Some("analysis_interrupted")
    } else if unmapped > 0 {
        Some("unknown_nozzle_assignment")
    } else if checked == 0 {
        Some("no_print_paths")
    } else if near_limit && finding.is_none() {
        Some("arc_near_nozzle_limit")
    } else if !complete {
        Some("incomplete_path_capture")
    } else {
        None
    };
    let status = if finding.is_some() {
        "failed"
    } else if reason.is_some() {
        "unmeasured"
    } else {
        "passed"
    };
    json!({"status":status,"printer_model":model,"nozzles":ranges,"checked_paths":checked,
        "unmapped_paths":unmapped,"finding":finding,"reason":reason,
        "scope":"Planned printing commands in the final G-code frame, counting each arc once. Toolhead clearance is separate."})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printing(material: Option<usize>, x: f64, z: f64) -> PlannedMove {
        PlannedMove {
            from_mm: [100., 10., z],
            to_mm: [x, 10., z],
            arc_error_mm: None,
            source_line: 42,
            layer: 1,
            object: None,
            role: PathRole::Part,
            material,
            travel: false,
            width_mm: Some(0.4),
            height_mm: Some(0.2),
        }
    }

    fn h2d() -> Value {
        json!({"printer_model":"Bambu Lab H2D","nozzle_count":2,
            "printable_area":["0x0","350x0","350x320","0x320"],"printable_height":"325",
            "extruder_printable_area":["0x0,325x0,325x320,0x320","25x0,350x0,350x320,25x320"],
            "extruder_printable_height":["320","325"]})
    }

    #[test]
    fn arc_extrema_count_once_and_respect_the_xy_error_bound() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.gcode");
        std::fs::write(&file, "; filament_map = 1").unwrap();
        for (x, status) in [
            (324.98, "passed"),
            (325.005, "unmeasured"),
            (325.02, "failed"),
        ] {
            let first = PlannedMove {
                arc_error_mm: Some(0.01),
                ..printing(Some(0), x, 0.2)
            };
            let second = PlannedMove {
                from_mm: first.to_mm,
                to_mm: first.from_mm,
                ..first.clone()
            };
            let result = analyze(&file, &h2d(), &[first, second], true, || true);
            assert_eq!(result["checked_paths"], 1);
            assert_eq!(result["status"], status);
        }
    }

    #[test]
    fn h2d_uses_material_map_and_checks_both_ends_only_during_printing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.gcode");
        std::fs::write(&file, "; filament_map = 2,1,2\n; CONFIG_BLOCK_END\n").unwrap();
        let paths = [
            printing(Some(0), 25., 325.),
            printing(Some(1), 0., 320.),
            printing(Some(2), 350., 325.),
            PlannedMove {
                travel: true,
                ..printing(Some(0), -5., 2.)
            },
            PlannedMove {
                layer: 0,
                ..printing(Some(0), -5., 2.)
            },
        ];
        let report = analyze(&file, &h2d(), &paths, true, || true);
        assert_eq!(report["status"], "passed");
        assert_eq!(report["nozzles"][0]["checked_paths"], 1);
        assert_eq!(report["nozzles"][1]["checked_paths"], 2);
        for (material, point, nozzle) in [
            (0, [24.9, 10., 0.2], "right"),
            (1, [325.1, 10., 0.2], "left"),
            (1, [30., 10., 320.1], "left"),
        ] {
            let bad = PlannedMove {
                from_mm: point,
                ..printing(Some(material), 100., point[2])
            };
            let result = analyze(&file, &h2d(), &[bad], false, || true);
            assert_eq!(result["status"], "failed");
            assert_eq!(result["finding"]["component"], nozzle);
            assert_eq!(result["finding"]["position_mm"], json!(point));
        }
    }

    #[test]
    fn h2d_requires_valid_mapping_and_complete_paths_for_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.gcode");
        let paths = [printing(Some(0), 10., 1.)];
        for text in [
            "",
            "; filament_map = 0",
            "; filament_map = 1\n; filament_map = 2",
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(
                analyze(&file, &h2d(), &paths, true, || true)["status"],
                "unmeasured"
            );
        }
        std::fs::write(&file, "; filament_map = 1").unwrap();
        for material in [None, Some(1)] {
            let unknown = printing(material, 1., 1.);
            assert_eq!(
                analyze(&file, &h2d(), &[unknown], true, || true)["unmapped_paths"],
                1
            );
        }
        assert_eq!(
            analyze(&file, &h2d(), &paths, false, || true)["status"],
            "unmeasured"
        );
        assert_eq!(
            analyze(&file, &h2d(), &[], true, || true)["status"],
            "unmeasured"
        );
        assert_eq!(
            analyze(&file, &h2d(), &paths, true, || false)["reason"],
            "analysis_interrupted"
        );
        let mut modified = h2d();
        modified["extruder_printable_height"][0] = json!("310");
        assert_eq!(
            analyze(&file, &modified, &paths, true, || true)["status"],
            "unmeasured"
        );
    }

    #[test]
    fn single_nozzle_limits_use_the_final_profile_height() {
        for (model, height, expected) in [
            ("Bambu Lab A1", "256", "passed"),
            ("Bambu Lab X1 Carbon", "250", "failed"),
            ("Bambu Lab A1 mini", "256", "unsupported"),
        ] {
            let printer = json!({"printer_model":model,"nozzle_count":1,
                "printable_area":["0x0","256x0","256x256","0x256"],"printable_height":height,
                "extruder_printable_area":[],"extruder_printable_height":["0"]});
            let result = analyze(
                Path::new("unused"),
                &printer,
                &[printing(None, 200., 251.)],
                true,
                || true,
            );
            assert_eq!(result["status"], expected);
        }
    }
}
