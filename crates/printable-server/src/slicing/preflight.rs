//! Retained collision evidence from the native output, independent of slice exit status.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use printable_geom::print_collision::{
    self, CheckState, ClearanceBox, CollisionReport, MAX_COLLISION_FINDINGS,
    MAX_PRINT_COORDINATE_MM, PlateGeometry,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{invalid, review};
use crate::error::ToolError;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineEnvelope {
    pub component: String,
    /// Occupied bounds relative to the active nozzle's G-code reference point.
    pub minimum_mm: [f64; 3],
    pub maximum_mm: [f64; 3],
    /// Manufacturer data, measured geometry or retained artifact supplying the bounds.
    pub source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitialPosition {
    /// Known nozzle position in the input G-code frame before its first command.
    pub position_mm: [f64; 3],
    /// Evidence establishing that starting position; never infer it from zeroes.
    pub source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreflightOptions {
    pub initial_position: Option<InitialPosition>,
    /// Machine components, including the gantry where applicable. Empty is unmeasured.
    #[serde(default)]
    pub machine_envelopes: Vec<MachineEnvelope>,
    /// Processing budget for all selected plates after native slicing.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    30
}

/// Inline state is a bounded index into the complete hash-bound artifact.
pub(super) fn compact(mut report: Value) -> Value {
    if let Some(plates) = report["plates"].as_object_mut() {
        let total = plates.len();
        let names = plates.keys().skip(32).cloned().collect::<Vec<_>>();
        for name in names {
            plates.remove(&name);
        }
        for plate in plates.values_mut() {
            for (object, key) in [
                ("", "findings"),
                ("planned_geometry", "potential_findings"),
                ("deposited_footprints", "items"),
                ("deposited_footprints", "separations"),
            ] {
                let value = if object.is_empty() {
                    &mut *plate
                } else {
                    &mut plate[object]
                };
                if let Some(items) = value.get_mut(key).and_then(Value::as_array_mut) {
                    let count = items.len();
                    items.truncate(32);
                    value[format!("{key}_count")] = json!(count);
                    value[format!("{key}_inline_truncated")] = json!(count > 32);
                }
            }
        }
        report["plates_count"] = json!(total);
        report["plates_inline_truncated"] = json!(total > 32);
    }
    report
}

impl Default for PreflightOptions {
    fn default() -> Self {
        Self {
            initial_position: None,
            machine_envelopes: Vec::new(),
            timeout_seconds: default_timeout(),
        }
    }
}

impl PreflightOptions {
    pub fn validate(&self) -> Result<(), ToolError> {
        if self.timeout_seconds == 0
            || Instant::now()
                .checked_add(Duration::from_secs(self.timeout_seconds))
                .is_none()
        {
            return Err(invalid(
                "collision processing budget must be positive and runtime-representable",
            ));
        }
        if self.initial_position.as_ref().is_some_and(|position| {
            position.source.trim().is_empty()
                || position
                    .position_mm
                    .iter()
                    .any(|value| !value.is_finite() || value.abs() > MAX_PRINT_COORDINATE_MM)
        }) {
            return Err(invalid(
                "initial nozzle position requires a source and finite coordinates",
            ));
        }
        for envelope in &self.machine_envelopes {
            if envelope.component.trim().is_empty()
                || envelope.component.len() > 256
                || envelope.source.trim().is_empty()
                || (0..3).any(|i| {
                    !envelope.minimum_mm[i].is_finite()
                        || !envelope.maximum_mm[i].is_finite()
                        || envelope.minimum_mm[i].abs() > MAX_PRINT_COORDINATE_MM
                        || envelope.maximum_mm[i].abs() > MAX_PRINT_COORDINATE_MM
                        || envelope.minimum_mm[i] >= envelope.maximum_mm[i]
                })
            {
                return Err(invalid(
                    "machine envelopes require a component, source and finite ordered bounds",
                ));
            }
        }
        Ok(())
    }

    pub fn deadline(&self) -> Option<Instant> {
        Instant::now().checked_add(Duration::from_secs(self.timeout_seconds))
    }
}

fn points(value: &Value) -> Option<Vec<[f64; 2]>> {
    value
        .as_array()?
        .iter()
        .map(|point| {
            let (x, y) = point.as_str()?.split_once('x')?;
            let point = [x.parse::<f64>().ok()?, y.parse::<f64>().ok()?];
            point
                .iter()
                .all(|v| v.is_finite() && v.abs() <= MAX_PRINT_COORDINATE_MM)
                .then_some(point)
        })
        .collect()
}

fn plate(printer: &Value) -> (Option<PlateGeometry>, bool) {
    let Some(boundary_mm) = points(&printer["printable_area"]).filter(|points| points.len() >= 3)
    else {
        return (None, false);
    };
    let (exclusions_mm, exclusions_known) = match points(&printer["bed_exclude_area"]) {
        Some(points) if points.is_empty() || points.as_slice() == [[0., 0.]] => (Vec::new(), true),
        Some(points) if points.len() >= 3 => (vec![points], true),
        _ => (Vec::new(), false),
    };
    (
        Some(PlateGeometry {
            boundary_mm,
            exclusions_mm,
        }),
        exclusions_known,
    )
}

/// A failed analysis is explicit evidence of missing clearance, while prepared
/// native artifacts remain available for correction and further inspection.
pub fn analyze(
    source: &Path,
    printer: &Value,
    options: &PreflightOptions,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
) -> Value {
    let result = deadline
        .ok_or_else(|| invalid("collision processing budget is no longer runtime-representable"))
        .and_then(|deadline| analyze_inner(source, printer, options, deadline, cancel));
    match result {
        Ok(value) => value,
        Err(error) => json!({
            "status":"unresolved",
            "checks":{"bed":"unmeasured","tower_interference":"unmeasured","toolhead":"unmeasured"},
            "processing_complete":false, "coverage_complete":false, "findings":[],
            "unresolved":[{"code":error.code(),"message":error.to_string()}],
            "physical_result":"not_observed",
        }),
    }
}

/// A partial capture can establish interference, but a missing segment can hide it.
fn measured(state: CheckState, covered: bool) -> CheckState {
    if !covered && state == CheckState::Passed {
        CheckState::Unmeasured
    } else {
        state
    }
}

fn planned_checks(
    plan: &CollisionReport,
    paths_complete: bool,
    motion_complete: bool,
    bed_exclusions_known: bool,
) -> Value {
    let checked = &plan.checked_paths;
    let deposits = paths_complete && !plan.missing_deposition_dimensions && plan.complete;
    json!({
        "scope":"Generated paths in the slicer's coordinate frame, including bounded arc segments. Deposition coverage starts at the first layer. Internal firmware motion is excluded.",
        "arc_error_limit_mm":print_collision::MAX_ARC_ERROR_MM,
        "potential_findings":plan.potential_findings,
        "potential_findings_truncated":plan.potential_findings_truncated,
        "checks":{
            "bed": measured(plan.bed, deposits && bed_exclusions_known && checked.bed > 0),
            "tower_interference": measured(plan.tower_interference,
                deposits && checked.prime_tower > 0 && checked.part_or_support > 0),
            "toolhead": measured(plan.toolhead, deposits && motion_complete && checked.toolhead > 0),
        },
        "checked_paths":checked,
        "deposition_capture_complete":paths_complete,
        "motion_capture_complete":motion_complete,
        "processing_complete":plan.complete,
        "missing_deposition_dimensions":plan.missing_deposition_dimensions,
    })
}

/// Keep established findings first when an independent plan overlaps them.
fn combined_findings(
    report: &CollisionReport,
    additional_plan: Option<&CollisionReport>,
    reach: &Value,
) -> (Vec<Value>, bool) {
    let mut findings = report.findings.iter().map(|f| json!(f)).collect::<Vec<_>>();
    let mut truncated = report.findings_truncated;
    if let Some(plan) = additional_plan {
        truncated |= plan.findings_truncated;
        for finding in &plan.findings {
            if report.findings.iter().any(|existing| {
                existing.kind == finding.kind
                    && existing.source_line == finding.source_line
                    && existing.other_source_line == finding.other_source_line
                    && existing.component == finding.component
            }) {
                continue;
            }
            if findings.len() >= MAX_COLLISION_FINDINGS {
                truncated = true;
                break;
            }
            let mut value = json!(finding);
            value["evidence"] = json!("planned_geometry_only");
            findings.push(value);
        }
    }
    if reach["status"] == "failed" {
        if findings.len() < MAX_COLLISION_FINDINGS {
            findings.push(reach["finding"].clone());
        } else {
            truncated = true;
        }
    }
    (findings, truncated)
}

fn analyze_inner(
    source: &Path,
    printer: &Value,
    options: &PreflightOptions,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let parsed = review::parse_for_preflight(
        source,
        deadline,
        cancel,
        options
            .initial_position
            .as_ref()
            .map(|position| position.position_mm),
        printer["printer_model"].as_str(),
    )?;
    let boxes = options
        .machine_envelopes
        .iter()
        .map(|envelope| ClearanceBox {
            component: envelope.component.clone(),
            minimum_mm: envelope.minimum_mm,
            maximum_mm: envelope.maximum_mm,
        })
        .collect::<Vec<_>>();
    let (plate, planar_exclusions_known) = plate(printer);
    let volumes_configured = printer["bed_exclusion_volumes_configured"].as_bool() == Some(true);
    let bed_exclusions_known = planar_exclusions_known && !volumes_configured;
    let continue_work = || Instant::now() < deadline && !cancel.is_cancelled();
    let definite_moves = parsed.definite_moves();
    let definite = definite_moves.as_ref();
    let mut report =
        print_collision::check_print_paths(definite, plate.as_ref(), &boxes, continue_work)
            .map_err(|error| invalid(&error.to_string()))?;
    let mut unresolved = parsed.unresolved.clone();
    // Check paths with known state first. When firmware obscures execution,
    // the independent plan can still reveal layout conflicts.
    let planned_moves = parsed.planned_moves();
    let planned = planned_moves.map(|moves| {
        print_collision::check_print_paths(moves, plate.as_ref(), &boxes, continue_work)
    });
    let paths_complete = parsed.complete && parsed.planned_complete;
    let motion_complete = parsed.complete && parsed.planned_motion_complete;
    let plan = match &planned {
        None => Some(&report),
        Some(Ok(plan)) => Some(plan),
        Some(Err(_)) => {
            unresolved.insert("invalid_planned_geometry".into());
            None
        }
    };
    let planned_geometry = plan
        .map(|plan| planned_checks(plan, paths_complete, motion_complete, bed_exclusions_known));
    let plan_processed = plan.is_some_and(|plan| plan.complete);
    // The footprints describe generated material, including material after a
    // tool change. Keep the known prefix if validation rejected the full plan.
    let footprint_moves = planned_moves.filter(|_| plan.is_some()).unwrap_or(definite);
    let nozzle_reach = super::reach::analyze(
        source,
        printer,
        planned_moves.unwrap_or(definite),
        paths_complete,
        continue_work,
    );
    let (findings, findings_truncated) = combined_findings(
        &report,
        planned.as_ref().and_then(|p| p.as_ref().ok()),
        &nozzle_reach,
    );
    if plate.is_none() {
        unresolved.insert("bed_boundary_not_available".into());
    }
    if !planar_exclusions_known {
        unresolved.insert("bed_exclusions_not_verified".into());
    }
    if volumes_configured {
        unresolved.insert("bed_exclusion_volumes_unmeasured".into());
    }
    report.bed = measured(report.bed, bed_exclusions_known);
    if !parsed.complete || !parsed.unresolved.is_empty() || definite.is_empty() {
        let unsupported = parsed.unresolved.iter().any(|reason| {
            reason.starts_with("unsupported_")
                || reason == "arc_clearance_not_checked"
                || reason.contains("inch G-code")
                || reason.contains("non-XY arc planes")
        });
        for state in [
            &mut report.bed,
            &mut report.tower_interference,
            &mut report.toolhead,
        ] {
            if *state != CheckState::Failed {
                *state = if unsupported && *state == CheckState::Passed {
                    CheckState::Unsupported
                } else {
                    CheckState::Unmeasured
                };
            }
        }
    }
    report.bed = measured(report.bed, report.checked_paths.bed > 0);
    report.tower_interference = measured(
        report.tower_interference,
        report.checked_paths.part_or_support + report.checked_paths.prime_tower > 0,
    );
    let processing_complete = parsed.complete
        && report.complete
        && plan_processed
        && nozzle_reach["reason"] != "analysis_interrupted";
    let coverage_complete = processing_complete
        && motion_complete
        && !findings_truncated
        && (nozzle_reach["status"] == "unsupported" || nozzle_reach["reason"].is_null())
        && unresolved.is_empty()
        && !report.missing_deposition_dimensions
        && [report.bed, report.tower_interference, report.toolhead]
            .iter()
            .all(|state| matches!(state, CheckState::Passed | CheckState::Failed));
    let status = if !findings.is_empty() {
        "blocked"
    } else if coverage_complete {
        "modeled_checks_passed"
    } else {
        "unresolved"
    };
    let (footprints, footprints_complete) =
        print_collision::deposited_footprints(footprint_moves, continue_work)
            .map_err(|error| invalid(&error.to_string()))?;
    let mut separations = Vec::new();
    let footprints_complete = footprints_complete
        && paths_complete
        && parsed.unresolved.is_empty()
        && planned_geometry.is_some();
    let mut separations_complete = footprints_complete;
    'separations: for (a_index, a) in footprints.iter().enumerate() {
        for (b_index, b) in footprints.iter().enumerate().skip(a_index + 1) {
            if a.role == b.role && a.object == b.object {
                continue;
            }
            if separations.len() >= 4096 || Instant::now() >= deadline || cancel.is_cancelled() {
                separations_complete = false;
                break 'separations;
            }
            separations.push(json!({"footprints":[a_index,b_index],
                "xy_gap_lower_bound_mm":print_collision::footprint_gap_lower_bound(a,b),
                "overlapping_bounds_establish_contact":false}));
        }
    }
    let mut plate_report = json!({
        "status":status, "coordinate_frame":"final_gcode", "units":"mm",
        "checks":{"bed":report.bed,"tower_interference":report.tower_interference,"toolhead":report.toolhead},
        "processing_complete":processing_complete,
        "coverage_complete":coverage_complete,
        "coverage":parsed.coverage,
        "checked_paths":report.checked_paths,
        "planned_geometry":planned_geometry,
        "nozzle_reach":nozzle_reach,
        "findings":findings,"findings_truncated":findings_truncated, "unresolved":unresolved,
        "missing_deposition_dimensions":report.missing_deposition_dimensions,
        "machine_envelopes":options.machine_envelopes,
        "initial_position":options.initial_position,
        "bed_geometry":plate,
        "bed_exclusions_known":bed_exclusions_known,
        "deposited_footprints":{"scope":"generated_plan","coordinate_frame":"final_gcode","units":"mm",
            "representation":"conservative_axis_aligned_bounds_of_rectangular_deposition",
            "complete":footprints_complete,"items":footprints,
            "separations_complete":separations_complete,"separations":separations,
            "limits":["Includes support, brim and tower paths only when explicit motion and deposition dimensions are available.",
                "Bounds may include empty space; zero lower-bound separation does not prove contact.",
                "Native object labels are retained; missing ownership is not assigned by proximity."]},
        "scope":"Explicit linear motion and rectangular line envelopes in execution order. A tower check can pass when no tower is present. The separate planned comparison requires both a tower and a part or support.",
        "limits":["firmware macro motion, deformation, buildup and post-slice modifications are not simulated",
            "part-to-part source geometry and rounded deposition shape are not established by this check"],
        "physical_result":"not_observed",
    });
    if parsed.coverage["arc_analysis"]["prime_tower_radius_mismatches"]
        .as_u64()
        .is_some_and(|count| count > 0)
    {
        plate_report["prime_tower_recommendation"] = json!(
            "Set the prime tower rotation to 0° or disable arc fitting, then re-slice and recheck the plate."
        );
    }
    Ok(plate_report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn analyze(
        source: &Path,
        printer: &Value,
        options: &PreflightOptions,
        deadline: Option<Instant>,
    ) -> Value {
        super::analyze(
            source,
            printer,
            options,
            deadline,
            &CancellationToken::new(),
        )
    }

    fn source(text: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    }

    fn known_start() -> PreflightOptions {
        PreflightOptions {
            initial_position: Some(InitialPosition {
                position_mm: [0.; 3],
                source: "synthetic program start".into(),
            }),
            ..PreflightOptions::default()
        }
    }

    #[test]
    fn startup_deposition_is_an_obstacle_for_later_layer_motion() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z1.2\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; CHANGE_LAYER\nG1 X15 Y5 Z0.2\nG1 Y15\n",
        );
        let mut options = known_start();
        options.machine_envelopes.push(MachineEnvelope {
            component: "shroud".into(),
            minimum_mm: [-0.1, -0.1, 0.5],
            maximum_mm: [0.1, 0.1, 1.5],
            source: "synthetic component".into(),
        });
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["checks"]["toolhead"], "failed");
        assert!(
            report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding["kind"] == "toolhead_interference"
                    && finding["other_source_line"] == 7)
        );
    }

    #[test]
    fn unclassified_startup_priming_and_stationary_extrusion_remain_unresolved() {
        let options = known_start();
        for (text, reason) in [
            (
                "G90\nM83\nG1 X10 Y10 Z0.2\nG1 X20 E1\n; CHANGE_LAYER\n",
                "custom_or_unclassified_motion_not_checked",
            ),
            (
                "M83\nG1 E1\n; CHANGE_LAYER\n",
                "stationary_extrusion_not_checked",
            ),
        ] {
            let gcode = source(text);
            let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
            assert_eq!(report["coverage_complete"], false);
            assert!(
                report["unresolved"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value == reason)
            );
        }
    }

    #[test]
    fn a_missing_initial_position_is_not_inferred_from_zero_coordinates() {
        let gcode = source(
            "G90\nM83\nG1 X0 Y0 Z0\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["coverage_complete"], false);
        assert!(
            report["unresolved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "motion_without_known_xyz_origin")
        );
        let mut options = known_start();
        options.initial_position.as_mut().unwrap().source.clear();
        assert!(options.validate().is_err());
        options.initial_position.as_mut().unwrap().source = "synthetic".into();
        options.initial_position.as_mut().unwrap().position_mm[0] = f64::NAN;
        assert!(options.validate().is_err());
    }

    #[test]
    fn absolute_extrusion_and_tool_selection_do_not_invent_machine_state() {
        let options = known_start();
        let printer = json!({"printable_area":["0x0","25x0","25x25","0x25"],"bed_exclude_area":[]});
        let body = "G90\nM82\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n";
        let gcode = source(body);
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert!(
            report["unresolved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "absolute_extrusion_origin_unknown")
        );
        let gcode = source(&format!("G92 E0\n{body}"));
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["unresolved"], json!([]));
        let gcode = source(&format!("G92 E0\n{body}T1\nG1 X10 Y10 Z0.2 E0\n"));
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["coverage_complete"], false);
        assert!(
            report["unresolved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "unsupported_firmware_toolchange_motion")
        );
    }

    #[test]
    fn native_success_does_not_prevent_a_positive_tower_collision_finding() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["checks"]["tower_interference"], "failed");
        assert_eq!(report["findings"][0]["kind"], "tower_interference");
        assert!(report["findings"][0]["source_line"].as_u64().is_some());
    }

    #[test]
    fn unsupported_later_motion_retains_an_earlier_collision() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\nG20\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["processing_complete"], false);
        assert_eq!(report["findings"][0]["kind"], "tower_interference");
        assert!(!report["unresolved"].as_array().unwrap().is_empty());
    }

    #[test]
    fn missing_or_invalid_bed_metadata_and_machine_geometry_remain_unmeasured() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n",
        );
        let options = PreflightOptions::default();
        for printer in [
            json!({}),
            json!({"printable_area":["0x0","25x0","25x25","0x25"],"bed_exclude_area":["bad"]}),
        ] {
            let report = analyze(gcode.path(), &printer, &options, options.deadline());
            assert_eq!(report["status"], "unresolved");
            assert_eq!(report["checks"]["bed"], "unmeasured");
            assert_eq!(report["checks"]["toolhead"], "unmeasured");
        }
    }

    #[test]
    fn native_empty_exclusion_and_unknown_exclusions_preserve_known_boundary_findings() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X30 E1\n",
        );
        let options = known_start();
        for (excluded, known) in [
            (json!(["0x0"]), true),
            (json!(["0.000x-0.0"]), true),
            (json!(["bad"]), false),
        ] {
            let printer =
                json!({"printable_area":["0x0","25x0","25x25","0x25"],"bed_exclude_area":excluded});
            let report = analyze(gcode.path(), &printer, &options, options.deadline());
            assert_eq!(report["checks"]["bed"], "failed");
            assert_eq!(report["status"], "blocked");
            assert_eq!(report["bed_exclusions_known"], known);
            assert!(
                report["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["kind"] == "outside_bed")
            );
            if !known {
                assert_eq!(report["coverage_complete"], false);
            }
        }
        let inside = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n",
        );
        let report = analyze(
            inside.path(),
            &json!({"printable_area":["0x0","25x0","25x25","0x25"],"bed_exclude_area":["0x0"]}),
            &options,
            options.deadline(),
        );
        assert_eq!(report["checks"]["bed"], "passed");
        let with_volume = json!({"printable_area":["0x0","25x0","25x25","0x25"],
            "bed_exclude_area":["0x0"],"bed_exclusion_volumes_configured":true});
        let report = analyze(inside.path(), &with_volume, &options, options.deadline());
        assert_eq!(report["checks"]["bed"], "unmeasured");
        assert_eq!(report["bed_exclusions_known"], false);
        assert_eq!(report["coverage_complete"], false);
        assert!(
            report["unresolved"]
                .as_array()
                .unwrap()
                .contains(&json!("bed_exclusion_volumes_unmeasured"))
        );
        let report = analyze(gcode.path(), &with_volume, &options, options.deadline());
        assert_eq!(report["checks"]["bed"], "failed");
        assert_eq!(report["status"], "blocked");
    }

    #[test]
    fn invalid_machine_geometry_is_rejected_before_native_preparation() {
        let mut options = PreflightOptions::default();
        options.machine_envelopes.push(MachineEnvelope {
            component: "shroud".into(),
            source: "manufacturer envelope".into(),
            minimum_mm: [0.; 3],
            maximum_mm: [1., 1., 0.],
        });
        assert!(options.validate().is_err());
        options.machine_envelopes[0].maximum_mm = [1., 1., 1e308];
        assert!(options.validate().is_err());
        options.machine_envelopes.clear();
        options.timeout_seconds = 0;
        assert!(options.validate().is_err());
    }

    #[test]
    fn setup_motion_can_be_reanchored_without_inventing_a_printing_origin() {
        let gcode = source(
            "G29\nG90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["checks"]["tower_interference"], "failed");
    }

    #[test]
    fn bambu_startup_preserves_planned_collisions_and_measures_checked_paths() {
        let options = PreflightOptions::default();
        let body = "M1002 judge_flag build_plate_detect_flag\nM622 S1\nM972 S19 P0 C0\nM623\nG90\nM83\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X10 Y10 Z0.2\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\n";
        let crossing = source(&format!("{body}G1 Y15 E1\n"));
        let separate = source(&format!("{body}G1 X22 E1\n"));
        for model in ["Bambu Lab A1", "Bambu Lab X1 Carbon", "Bambu Lab H2D"] {
            let printer = json!({"printer_model":model,"printable_area":["0x0","30x0","30x30","0x30"],"bed_exclude_area":[]});
            let report = analyze(crossing.path(), &printer, &options, options.deadline());
            assert_eq!(report["status"], "blocked", "{report}");
            let plan = &report["planned_geometry"];
            assert_eq!(plan["checks"]["tower_interference"], "failed");
            assert_eq!(plan["checked_paths"]["bed"], 2);
            assert_eq!(plan["checked_paths"]["part_or_support"], 1);
            assert_eq!(plan["checked_paths"]["prime_tower"], 1);
            assert_eq!(plan["checked_paths"]["toolhead"], 0);
            assert_eq!(report["coverage"]["deposition"]["planned"], 2);
            assert_eq!(report["coverage"]["deposition"]["definite"], 0);
            assert_eq!(report["checked_paths"]["prime_tower"], 0);
            assert_eq!(report["deposited_footprints"]["complete"], false);
            assert_eq!(
                report["deposited_footprints"]["separations_complete"],
                false
            );
            assert_eq!(report["findings"][0]["kind"], "tower_interference");
            assert_eq!(report["findings"][0]["source_line"], 15);
            assert_eq!(report["findings"][0]["other_source_line"], 12);
            assert_eq!(report["findings"][0]["evidence"], "planned_geometry_only");
            assert!(report["findings"][0]["material"].is_null());
            assert_eq!(report["coverage_complete"], false);
            assert_eq!(report["checks"]["toolhead"], "unmeasured");
            assert_eq!(report["physical_result"], "not_observed");

            let report = analyze(separate.path(), &printer, &options, options.deadline());
            assert_eq!(report["status"], "unresolved", "{report}");
            assert_eq!(
                report["planned_geometry"]["checks"]["tower_interference"],
                "passed"
            );
            assert_eq!(report["coverage_complete"], false);
        }
    }

    #[test]
    fn generated_footprints_keep_the_tower_after_an_unverified_tool_change() {
        let gcode = source(
            "G90\nM83\nT0\nG92 E0\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X10 Y10 Z0.2\nG1 X20 E1\nT1\nG92 E0\n; FEATURE: Prime tower\nG1 X30 Y10 Z0.2\nG1 Y20 E1\n",
        );
        let mut options = known_start();
        options.machine_envelopes.push(MachineEnvelope {
            component: "obstructing head".into(),
            minimum_mm: [-30., -30., -0.1],
            maximum_mm: [30., 30., 10.],
            source: "synthetic obstruction".into(),
        });
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked", "{report}");
        assert_eq!(report["checks"]["toolhead"], "unsupported");
        assert_eq!(report["planned_geometry"]["checks"]["toolhead"], "failed");
        assert_eq!(report["findings"][0]["kind"], "toolhead_interference");
        assert_eq!(report["findings"][0]["evidence"], "planned_geometry_only");
        let footprints = &report["deposited_footprints"];
        assert_eq!(footprints["scope"], "generated_plan");
        assert_eq!(footprints["complete"], false);
        assert_eq!(footprints["separations_complete"], false);
        assert_eq!(footprints["items"].as_array().unwrap().len(), 2);
        assert!(
            footprints["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["role"] == "prime_tower"
                    && item["material"] == 1
                    && item["first_source_line"] == 15)
        );
        assert_eq!(footprints["separations"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn planned_travel_uses_supplied_machine_geometry_without_claiming_firmware_clearance() {
        let gcode = source(
            "M972 S19 P0 C0\nG90\nM83\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X10 Y10 Z1.2\nG1 X20 E1\nG1 X15 Y5 Z0.2\nG1 Y15\n",
        );
        let mut options = known_start();
        options.machine_envelopes.push(MachineEnvelope {
            component: "shroud".into(),
            minimum_mm: [-0.1, -0.1, 0.5],
            maximum_mm: [0.1, 0.1, 1.5],
            source: "synthetic component".into(),
        });
        let printer = json!({"printer_model":"Bambu Lab H2D"});
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["status"], "blocked", "{report}");
        assert_eq!(report["planned_geometry"]["checks"]["toolhead"], "failed");
        // The initial position makes the approach measurable as well as
        // the descent and the crossing after the deposited wall.
        assert_eq!(
            report["planned_geometry"]["checked_paths"]["toolhead_travel"],
            3
        );
        assert_eq!(report["checked_paths"]["toolhead"], 0);
        assert_eq!(report["findings"][0]["kind"], "toolhead_interference");
        assert_eq!(report["findings"][0]["evidence"], "planned_geometry_only");
        assert_eq!(report["coverage_complete"], false);
    }

    #[test]
    fn curved_paths_can_clear_a_tower_or_report_a_possible_overlap_without_blocking() {
        let program = "G90\nM83\nG1 X5 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG2 X15 Y10 I5 J0 E1\n; FEATURE: Prime tower\n";
        let options = known_start();
        let printer = json!({"printable_area":["0x0","30x0","30x30","0x30"],"bed_exclude_area":[]});
        for (start, end, overlaps) in [(9, 11, false), (14, 16, true)] {
            let gcode = source(&format!("{program}G1 X10 Y{start}\nG1 Y{end} E1\n"));
            let report = analyze(gcode.path(), &printer, &options, options.deadline());
            assert_eq!(report["status"], "unresolved", "{report}");
            assert_eq!(report["findings"], json!([]));
            assert_eq!(report["coverage"]["arc_analysis"]["planned"], 1);
            let plan = &report["planned_geometry"];
            assert_eq!(
                plan["checked_paths"]["arc_segments"],
                report["coverage"]["arc_analysis"]["segments"]
            );
            assert!(plan["checked_paths"]["arc_segments"].as_u64().unwrap() > 1);
            assert_eq!(plan["checks"]["bed"], "passed");
            if overlaps {
                assert_eq!(plan["checks"]["tower_interference"], "unmeasured");
                let finding = &plan["potential_findings"][0];
                assert_eq!(finding["kind"], "tower_interference");
                assert_eq!(finding["evidence"], "possible_arc_overlap");
                assert_eq!(finding["other_source_line"], 8);
            } else {
                assert_eq!(plan["checks"]["tower_interference"], "passed");
                assert_eq!(plan["potential_findings"], json!([]));
            }
        }
    }

    #[test]
    fn an_unchecked_arc_prevents_a_clear_plan_even_with_complete_straight_lines() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\nG2 X25 Y10 I2 J0 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 X18 E1\n",
        );
        let options = known_start();
        let printer = json!({"printable_area":["0x0","30x0","30x30","0x30"],"bed_exclude_area":[]});
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["status"], "unresolved");
        assert_eq!(report["coverage"]["arcs"], 1);
        assert_eq!(report["coverage"]["arc_analysis"]["invalid"], 1);
        assert_eq!(report["coverage"]["deposition"]["candidates"], 3);
        assert_eq!(report["coverage"]["deposition"]["planned"], 2);
        assert_eq!(
            report["coverage"]["deposition"]["first_planned_skip"]["source_line"],
            9
        );
        let plan = &report["planned_geometry"];
        assert_eq!(plan["checked_paths"]["prime_tower"], 1);
        assert_eq!(plan["checks"]["tower_interference"], "unmeasured");
        assert_eq!(plan["checks"]["bed"], "unmeasured");
        assert_eq!(plan["deposition_capture_complete"], false);
        assert_eq!(plan["motion_capture_complete"], false);
    }

    #[test]
    fn only_inconsistent_tower_radii_trigger_tower_advice_even_after_a_part_error() {
        let program = "G90\nM83\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X5 Y5 Z0.2\nG2 X10 Y5 I2 J0 E1\n; FEATURE: Prime tower\nG1 X12 Y10\n";
        let options = known_start();
        for (command, expected) in [
            ("G3 X16 Y10 I2 J0 E1", false),
            ("G3 I0 J0 E1", false),
            ("G3 X16 Y10 I0 J0 E1", true),
            ("G3 X17 Y10 I2 J0 E1", true),
        ] {
            let gcode = source(&format!("{program}{command}\n"));
            let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
            let compact = compact(json!({"plates":{"plate_2.gcode":report}}));
            let plate = &compact["plates"]["plate_2.gcode"];
            assert_eq!(plate["status"], "unresolved");
            let analysis = &plate["coverage"]["arc_analysis"];
            assert_eq!(analysis["first_radius_mismatch"]["source_line"], 8);
            if expected {
                assert_eq!(
                    analysis["first_prime_tower_radius_mismatch"]["source_line"],
                    11
                );
                assert_eq!(
                    plate["prime_tower_recommendation"],
                    "Set the prime tower rotation to 0° or disable arc fitting, then re-slice and recheck the plate."
                );
            } else {
                assert!(plate.get("prime_tower_recommendation").is_none());
            }
        }
    }

    fn h2d() -> Value {
        json!({"printer_model":"Bambu Lab H2D","nozzle_count":2,
            "printable_area":["0x0","350x0","350x320","0x320"],"printable_height":"325",
            "extruder_printable_area":["0x0,325x0,325x320,0x320","25x0,350x0,350x320,25x320"],
            "extruder_printable_height":["320","325"],"bed_exclude_area":[]})
    }

    #[test]
    fn split_repayment_outside_h2d_reach_is_not_a_deposit() {
        let gcode = source(
            "; filament_map = 1,2\nM83\nT0\nG1 X310 Y50 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 E-1\nG1 E0.9999\nG1 X330 E0.0001\nG1 X300\nG1 X299 E1\n",
        );
        let options = known_start();
        let report = analyze(gcode.path(), &h2d(), &options, options.deadline());
        assert_eq!(report["nozzle_reach"]["status"], "passed");
        assert_eq!(report["nozzle_reach"]["checked_paths"], 1);
        assert_eq!(report["coverage"]["deposition"]["candidates"], 1);
    }

    #[test]
    fn unknown_initial_retraction_prevents_a_false_h2d_reach_pass() {
        let printer = h2d();
        let gcode = source(
            "; filament_map = 1,2\nM83\nG1 E-1\nT0\nG1 X330 Y50 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X310 E1\nG1 X300 E1\n",
        );
        let options = known_start();
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        // The first path may deposit beyond the left nozzle's reach or only
        // restore retracted filament. The second is entirely within reach.
        assert_eq!(report["nozzle_reach"]["checked_paths"], 1);
        assert_eq!(report["nozzle_reach"]["status"], "unmeasured");
        assert_eq!(report["nozzle_reach"]["reason"], "incomplete_path_capture");
        assert_eq!(
            report["planned_geometry"]["deposition_capture_complete"],
            false
        );
    }

    #[test]
    fn nozzle_reach_can_block_a_path_within_the_planar_bed() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z257\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n",
        );
        let printer = json!({"printer_model":"Bambu Lab A1","nozzle_count":1,
            "printable_area":["0x0","256x0","256x256","0x256"],"bed_exclude_area":[],
            "printable_height":"256","extruder_printable_area":[],"extruder_printable_height":["0"]});
        let options = known_start();
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["status"], "blocked", "{report}");
        assert_eq!(report["planned_geometry"]["checks"]["bed"], "passed");
        assert_eq!(report["nozzle_reach"]["status"], "failed");
        assert_eq!(report["findings"][0]["kind"], "nozzle_reach");
        assert_eq!(report["findings"][0]["evidence"], "planned_nozzle_reach");
    }

    #[test]
    fn conditional_firmware_paths_are_not_treated_as_unconditional_deposition() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nM622 J1\nG1 X20 E1\nM623\nG1 X15 Y5 Z0.2\n; FEATURE: Prime tower\nG1 Y15 E1\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "unresolved");
        assert!(report["findings"].as_array().unwrap().is_empty());
        assert_eq!(report["checks"]["tower_interference"], "unsupported");
        assert_eq!(
            report["planned_geometry"]["checks"]["tower_interference"],
            "unmeasured"
        );
        assert_eq!(
            report["planned_geometry"]["checked_paths"]["part_or_support"],
            0
        );
        assert_eq!(
            report["planned_geometry"]["deposition_capture_complete"],
            false
        );
    }

    #[test]
    fn conditional_extrusion_cannot_fabricate_deposition_after_xyz_reanchoring() {
        let body = "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 E-1\nM622 J1\nG1 E1\nM623\nG1 X10 Y10 Z0.2\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5 Z0.2\nG1 Y15 E1\n";
        let gcode = source(body);
        let options = known_start();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "unresolved");
        assert_eq!(report["checks"]["tower_interference"], "unsupported");
        assert!(report["findings"].as_array().unwrap().is_empty());

        let earlier_collision = "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n";
        let gcode = source(&format!("{earlier_collision}{body}"));
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["coverage_complete"], false);
        assert!(
            report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding["kind"] == "tower_interference"
                    && finding["source_line"].as_u64().unwrap() < 13)
        );
    }

    #[test]
    fn canceled_or_expired_analysis_does_not_clear_empty_coverage() {
        let gcode = source("G90\nM83\nG1 X10 Y10 Z0.2\n");
        let options = PreflightOptions::default();
        let token = CancellationToken::new();
        token.cancel();
        let canceled = super::analyze(
            gcode.path(),
            &json!({}),
            &options,
            options.deadline(),
            &token,
        );
        assert_eq!(canceled["status"], "unresolved");
        assert_eq!(canceled["processing_complete"], false);
        assert_eq!(canceled["coverage_complete"], false);
        let expired = analyze(gcode.path(), &json!({}), &options, Some(Instant::now()));
        assert_eq!(expired["status"], "unresolved");
        assert_eq!(expired["coverage_complete"], false);
        let unrepresentable = analyze(gcode.path(), &json!({}), &options, None);
        assert_eq!(unrepresentable["status"], "unresolved");
        assert_eq!(unrepresentable["coverage_complete"], false);
    }

    #[test]
    fn a_move_that_only_restores_retracted_filament_is_not_an_obstacle() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 E-1\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n",
        );
        let options = known_start();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["checks"]["tower_interference"], "passed");
        assert!(report["findings"].as_array().unwrap().is_empty());
    }

    #[test]
    fn unknown_absolute_origin_cannot_create_an_obstacle_from_unknown_retraction_debt() {
        let options = known_start();
        let printer = json!({"printable_area":["0x0","50x0","50x50","0x50"],"bed_exclude_area":[]});
        for reset in ["", "G92 E0\nM83\n"] {
            let gcode = source(&format!(
                "G90\nM82\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 E1\n{reset}G1 X20 E2\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E3\n"
            ));
            let report = analyze(gcode.path(), &printer, &options, options.deadline());
            assert_eq!(report["status"], "unresolved");
            assert!(report["findings"].as_array().unwrap().is_empty());
            assert!(
                report["unresolved"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == "absolute_extrusion_origin_unknown")
            );
            assert_eq!(report["coverage_complete"], false);
        }
    }

    #[test]
    fn inline_evidence_is_bounded_without_hiding_aggregate_failure_or_analysis_truncation() {
        let plate = json!({"status":"blocked","findings":(0..100).map(|i|json!({"source_line":i})).collect::<Vec<_>>(),
            "findings_truncated":true,"planned_geometry":{"potential_findings":vec![json!({});100]},
            "deposited_footprints":{"items":vec![json!({});100],"separations":vec![json!({});100]}});
        let plates = (0..40)
            .map(|i| (format!("plate_{i}.gcode"), plate.clone()))
            .collect::<serde_json::Map<_, _>>();
        let compact = compact(json!({"status":"blocked","plates":plates}));
        assert_eq!(compact["status"], "blocked");
        assert_eq!(compact["plates_count"], 40);
        assert_eq!(compact["plates_inline_truncated"], true);
        assert_eq!(compact["plates"].as_object().unwrap().len(), 32);
        for plate in compact["plates"].as_object().unwrap().values() {
            assert_eq!(plate["findings"].as_array().unwrap().len(), 32);
            assert_eq!(plate["findings_count"], 100);
            assert_eq!(plate["findings_inline_truncated"], true);
            assert_eq!(plate["findings_truncated"], true);
            assert_eq!(plate["planned_geometry"]["potential_findings_count"], 100);
            assert_eq!(
                plate["planned_geometry"]["potential_findings"]
                    .as_array()
                    .unwrap()
                    .len(),
                32
            );
            assert_eq!(plate["deposited_footprints"]["items_count"], 100);
            assert_eq!(plate["deposited_footprints"]["separations_count"], 100);
        }
    }

    #[test]
    fn unsupported_firmware_commands_cannot_leave_a_false_clearance_pass() {
        let baseline = "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n";
        let printer = json!({"printable_area":["0x0","50x0","50x50","0x50"],"bed_exclude_area":[]});
        let mut options = known_start();
        options.machine_envelopes.push(MachineEnvelope {
            component: "shroud".into(),
            minimum_mm: [-1., -1., 1.],
            maximum_mm: [1., 1., 4.],
            source: "synthetic geometry".into(),
        });
        let original = source(baseline);
        assert_eq!(
            analyze(original.path(), &printer, &options, options.deadline())["status"],
            "modeled_checks_passed"
        );
        for command in [
            "SET_GCODE_OFFSET X=100 MOVE=0",
            "VENDOR_POSITION_MACRO",
            "M206 X100",
            "M218 X100",
            "M98 P\"motion.g\"",
            "M99",
            "M9999 P1",
        ] {
            for text in [
                format!("{command}\n{baseline}"),
                format!("{baseline}{command}\nG1 X25 E1\n"),
            ] {
                let gcode = source(&text);
                let report = analyze(gcode.path(), &printer, &options, options.deadline());
                assert_eq!(report["status"], "unresolved", "{command}: {report}");
                assert_eq!(report["coverage_complete"], false, "{command}: {report}");
                assert!(!report["unresolved"].as_array().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn standard_temperature_and_fan_commands_preserve_explicit_linear_motion() {
        let gcode = source(
            "M104 S200\nG90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nM109 S200\nM106 S255\nG1 X20 E1\nM107\n",
        );
        let options = known_start();
        let printer = json!({"printable_area":["0x0","25x0","25x25","0x25"],"bed_exclude_area":[]});
        let report = analyze(gcode.path(), &printer, &options, options.deadline());
        assert_eq!(report["checks"]["tower_interference"], "passed");
        assert_eq!(report["unresolved"], json!([]));
    }

    #[test]
    fn a_later_named_macro_does_not_discard_an_established_collision() {
        let gcode = source(
            "G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\nSET_GCODE_OFFSET X=100 MOVE=0\nG1 X25 E1\n",
        );
        let options = PreflightOptions::default();
        let report = analyze(gcode.path(), &json!({}), &options, options.deadline());
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["checks"]["tower_interference"], "failed");
        assert!(!report["unresolved"].as_array().unwrap().is_empty());
    }
}
