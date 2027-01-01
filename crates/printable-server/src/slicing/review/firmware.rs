//! Conditional firmware blocks affect the interpretation of later G-code.
//! Keep the slicer's explicit plan distinct from movements the firmware may add.
use super::{BTreeMap, Parser, PathRole, PreflightCapture, Retraction, Serialize, Value, json};

#[derive(Default)]
pub(super) struct Firmware {
    pub bambu: bool,
    pub physical_gap: Option<&'static str>,
    pub xyz_mode_unknown: bool,
    pub e_mode_unknown: bool,
    pub material_unknown: bool,
    pub selected_material: bool,
    pub conditional_tool: bool,
    pub unknown_tool_debt: bool,
    pub malformed: bool,
    branches: Vec<Branch>,
    ams: Option<usize>,
}

struct Branch {
    position: [f64; 4],
    offset: [f64; 3],
    known: [bool; 3],
    unknown_origin: [bool; 3],
    known_e: bool,
    relative: Option<bool>,
    relative_e: Option<bool>,
    material: usize,
    material_unknown: bool,
    conditional_tool: bool,
    // Record only tools touched in this block, even when blocks nest.
    debt: BTreeMap<Option<usize>, (Retraction, bool)>,
}

impl Firmware {
    pub fn conditional(&self) -> bool {
        self.malformed || !self.branches.is_empty() || self.ams.is_some()
    }

    pub fn remember_debt(&mut self, material: Option<usize>, debt: Retraction, uncertain: bool) {
        if let Some(branch) = self.branches.last_mut() {
            branch.debt.entry(material).or_insert((debt, uncertain));
        }
    }
}

impl Parser {
    pub(super) fn firmware_command(&mut self, command: &str, args: &str) -> bool {
        let Some(c) = &mut self.preflight else {
            return false;
        };
        let fw = &mut c.firmware;
        let mut words = args.split_ascii_whitespace();
        let first = words.next().unwrap_or_default();
        match command {
            "G90" | "G91" => fw.xyz_mode_unknown = false,
            "M82" | "M83" => fw.e_mode_unknown = false,
            "M622" => {
                c.unresolved
                    .insert("unsupported_conditional_firmware_motion".into());
                if !matches!(first, "J0" | "J1" | "J2" | "S1") || words.next().is_some() {
                    fw.malformed = true;
                }
                fw.branches.push(Branch {
                    position: self.position,
                    offset: self.coordinate_offset,
                    known: c.known_position,
                    unknown_origin: c.unknown_origin,
                    known_e: c.known_extrusion,
                    relative: (!fw.xyz_mode_unknown).then_some(self.relative),
                    relative_e: (!fw.e_mode_unknown).then_some(self.relative_e),
                    material: self.material,
                    material_unknown: fw.material_unknown,
                    conditional_tool: fw.conditional_tool,
                    debt: BTreeMap::new(),
                });
                return true;
            }
            "M623" => {
                if !first.is_empty() {
                    fw.malformed = true;
                }
                let Some(entry) = fw.branches.pop() else {
                    fw.malformed = true;
                    c.unresolved
                        .insert("unsupported_unmatched_firmware_block".into());
                    return true;
                };
                // The printer may have skipped this block. Retain only values
                // that agree on both paths, including the physical XYZE origins.
                for axis in 0..3 {
                    c.unknown_origin[axis] |= entry.unknown_origin[axis]
                        || entry.offset[axis] != self.coordinate_offset[axis];
                    c.known_position[axis] &= entry.known[axis]
                        && entry.position[axis] == self.position[axis]
                        && !c.unknown_origin[axis];
                }
                c.known_extrusion &= entry.known_e && self.position[3] == entry.position[3];
                fw.xyz_mode_unknown |= entry.relative != Some(self.relative);
                fw.e_mode_unknown |= entry.relative_e != Some(self.relative_e);
                fw.conditional_tool |= entry.conditional_tool
                    || entry.material != self.material
                    || entry.material_unknown != fw.material_unknown;
                fw.material_unknown |= fw.conditional_tool;
                for (tool, (debt, uncertain)) in entry.debt {
                    // A nested block may have been the first to touch this
                    // tool. Preserve its entry balance for the outer skip.
                    fw.remember_debt(tool, debt, uncertain);
                    let current = c.retracted_mm.entry(tool).or_default();
                    current.peak = current.peak.max(debt.peak);
                    if uncertain || current.remaining != debt.remaining {
                        current.remaining = current.remaining.max(debt.remaining);
                        c.bounded_retractions.insert(tool);
                    }
                }
                return true;
            }
            // The decimal suffix is part of the opcode. This sets a flag
            // default for older firmware and does not open a nested block.
            "M622.1" if fw.bambu && matches!(first, "S0" | "S1") && words.next().is_none() => {
                return true;
            }
            "M1002"
                if fw.bambu
                    && matches!(
                        first,
                        "judge_flag"
                            | "set_flag"
                            | "gcode_claim_action"
                            | "set_gcode_claim_speed_level"
                    ) =>
            {
                return true;
            }
            // The shutdown script uses P-1 to finish the timelapse at a
            // safe position. The path there is internal to the printer.
            "M991" if fw.bambu && args.trim() == "S0 P-1" => {
                c.known_position = [false; 3];
                fw.physical_gap
                    .get_or_insert("unsupported_timelapse_motion");
                c.unresolved.insert("unsupported_timelapse_motion".into());
                return true;
            }
            "M991"
                if fw.bambu
                    && first == "S0"
                    && words.next().is_some_and(|p| {
                        p.strip_prefix('P')
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                    })
                    && words.next().is_none() =>
            {
                return true;
            }
            "M620" | "M621" if fw.bambu => {
                // Only the S form wraps an AMS selection. D, M and Q have
                // separate uses in the H2D profiles. A T command inside this
                // wrapper identifies the *planned* slot, not a physical switch.
                if let Some(s) = first.strip_prefix('S') {
                    let slot = s.strip_suffix('A').unwrap_or(s).parse::<usize>().ok();
                    let valid = if command == "M620" {
                        slot.is_some_and(|slot| fw.ams.replace(slot).is_none())
                    } else {
                        slot.is_some() && fw.ams.take() == slot
                    };
                    if !valid {
                        fw.malformed = true;
                        c.unresolved
                            .insert("unsupported_unmatched_ams_block".into());
                    }
                }
                fw.physical_gap
                    .get_or_insert("unsupported_firmware_toolchange_motion");
            }
            "T1000" | "T1001" | "T1100" | "T255" | "T65535" | "T65279" if fw.bambu => {
                // These maintenance selectors are not filament slot numbers.
                c.known_position = [false; 3];
                c.known_extrusion = false;
                if matches!(command, "T255" | "T65535" | "T65279") {
                    fw.material_unknown = true;
                }
                fw.physical_gap
                    .get_or_insert("unsupported_firmware_toolchange_motion");
                c.unresolved
                    .insert("unsupported_firmware_toolchange_motion".into());
                return true;
            }
            _ => {}
        }
        false
    }
}

#[derive(Default, Serialize)]
pub(super) struct MotionCoverage {
    pub linear: Counts,
    pub deposition: Counts,
    pub features: BTreeMap<PathRole, Counts>,
    pub deposition_features: BTreeMap<PathRole, Counts>,
    pub arcs: u64,
    pub arc_analysis: super::arc::ArcAnalysis,
    pub arc_features: BTreeMap<PathRole, u64>,
}

#[derive(Default, Serialize)]
pub(super) struct Counts {
    candidates: u64,
    planned: u64,
    definite: u64,
    skipped: u64,
    first_skip: Option<Value>,
    first_planned_skip: Option<Value>,
}

impl Counts {
    fn record(
        &mut self,
        line: u64,
        layer: u32,
        plan_gap: Option<&str>,
        physical_gap: Option<&str>,
    ) {
        self.candidates += 1;
        let evidence = |reason: &str| json!({"source_line":line,"layer":layer,"reason":reason});
        if let Some(reason) = plan_gap {
            self.first_planned_skip
                .get_or_insert_with(|| evidence(reason));
        } else {
            self.planned += 1;
        }
        if let Some(reason) = plan_gap.or(physical_gap) {
            self.skipped += 1;
            self.first_skip.get_or_insert_with(|| evidence(reason));
        } else {
            self.definite += 1;
        }
    }
}

impl PreflightCapture {
    pub(super) fn select_material(&mut self, material: usize) {
        self.firmware.selected_material = true;
        // Before the first selection, any material could have been active.
        // Give each slot the outstanding upper bound only on first use.
        if self.uncertain_extrusion.contains(&None) {
            self.firmware.unknown_tool_debt = true;
        }
        let initial = self.retracted_mm.get(&None).copied().unwrap_or_default();
        let slot = Some(material);
        self.retracted_mm.entry(slot).or_insert_with(|| {
            if initial.remaining > 0. {
                self.bounded_retractions.insert(slot);
            }
            initial
        });
    }

    pub(super) fn record_motion(&mut self, layer: u32, role: PathRole, plan_gap: Option<&str>) {
        let physical_gap = self.firmware.physical_gap;
        self.coverage
            .linear
            .record(self.source_line, layer, plan_gap, physical_gap);
        self.coverage.features.entry(role).or_default().record(
            self.source_line,
            layer,
            plan_gap,
            physical_gap,
        );
    }

    pub(super) fn record_deposition(
        &mut self,
        layer: u32,
        role: PathRole,
        plan_gap: Option<&str>,
        arc: bool,
    ) {
        let physical_gap = self
            .firmware
            .physical_gap
            .or(arc.then_some("arc_approximated_in_plan"));
        self.coverage
            .deposition
            .record(self.source_line, layer, plan_gap, physical_gap);
        self.coverage
            .deposition_features
            .entry(role)
            .or_default()
            .record(self.source_line, layer, plan_gap, physical_gap);
        self.planned_incomplete |= layer > 0 && plan_gap.is_some();
    }
}

// These commands occur in the supported slicer's A1, X1 Carbon and H2D
// profiles. They may change real motion. Keep subsequent explicit coordinates
// only in the slicer's frame, without claiming that the machine follows them.
// In particular M620.1 and M620.10 must remain distinct string opcodes.
pub(super) fn opaque_bambu(command: &str) -> bool {
    const PROFILE_COMMANDS: &[&str] = &[
        "G28.14", "G28.140", "G2814", "G29", "G29.1", "G29.2", "G29.20", "G29.4", "G29.7", "G29.9",
        "G29.99", "G39", "G39.1", "G39.3", "G39.4", "G150", "G150.1", "G150.2", "G150.3", "G151",
        "G380", "G3811", "G383", "G383.3", "G392", "M17", "M18", "M73.2", "M142", "M145", "M145.2",
        "M201.2", "M211", "M290", "M412", "M481", "M500", "M620.1", "M620.3", "M620.6", "M620.10",
        "M620.11", "M620.13", "M620.15", "M620.17", "M624", "M625", "M628", "M629", "M630", "M632",
        "M633", "M901", "M960", "M963", "M964", "M969", "M970.2", "M970.3", "M971", "M9711",
        "M972", "M973", "M974", "M975", "M976", "M977", "M980.3", "M981", "M982.2", "M983",
        "M983.1", "M983.3", "M983.4", "M9833", "M9833.2", "M984", "M993", "M1002", "M1003",
        "M1004", "M1006", "M1007", "M1009", "M1012.5", "M1015.3", "M1015.4", "M1026", "SYNC",
    ];
    PROFILE_COMMANDS.contains(&command)
}

impl MotionCoverage {
    pub fn all_deposits_captured(&self) -> bool {
        self.deposition.planned == self.deposition.candidates
    }
    pub fn motion_complete(&self) -> bool {
        self.arcs == self.arc_analysis.planned && self.linear.planned == self.linear.candidates
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ParsedPaths, parse_for_preflight};
    use std::{
        io::Write,
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    fn parse(text: &str, model: &str) -> ParsedPaths {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        parse_for_preflight(
            file.path(),
            Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
            Some([0.; 3]),
            Some(model),
        )
        .unwrap()
    }

    const LAYER: &str =
        "G90\nM83\n; CHANGE_LAYER\n; LINE_WIDTH: 0.4\n; LAYER_HEIGHT: 0.2\n; FEATURE: Outer wall\n";

    #[test]
    fn nested_blocks_keep_agreed_state_and_identify_skipped_paths() {
        let paths = parse(
            &format!(
                "{LAYER}M622.1 S1\nM1002 judge_flag timelapse_record_flag\nM622 J1\nM622 J2\nG1 X50 E1\nG1 X0\nM623\nM623\nM991 S0 P1\nG1 X5 E1\n"
            ),
            "Bambu Lab A1",
        );
        assert_eq!(paths.definite_moves().len(), 1);
        assert_eq!(paths.definite_moves()[0].from_mm, [0.; 3]);
        assert_eq!(paths.definite_moves()[0].material, None);
        assert_eq!(paths.coverage["linear"]["candidates"], 3);
        assert_eq!(paths.coverage["features"]["part"]["skipped"], 2);
        assert_eq!(paths.coverage["linear"]["first_skip"]["source_line"], 11);
        assert_eq!(paths.coverage["deposition"]["planned"], 1);
        assert!(!paths.planned_complete);
    }

    #[test]
    fn unknown_modes_offsets_and_unbalanced_blocks_never_create_paths() {
        for block in [
            "M622 J1\nG91\nM623",
            "M622 J0\nG92 X20\nM623",
            "M622 J1\nM82\nM623",
            "M623",
            "M622 J1",
            "M622 J7\nM623",
            "M622 J1\nM623 S4",
            "M620 S1A\nM621 S2A",
            "M9999",
            "M620.100 S1",
        ] {
            let paths = parse(
                &format!("{LAYER}{block}\nG1 X10 Y5 Z1 E1\nG1 X20 E1\n"),
                "Bambu Lab H2D",
            );
            assert!(paths.definite_moves().is_empty(), "{block}");
            assert!(paths.planned_moves().is_none(), "{block}");
            assert!(!paths.planned_complete, "{block}");
        }
    }

    #[test]
    fn unassigned_retraction_is_an_upper_bound_for_each_selected_material() {
        for model in ["Bambu Lab H2D", "Bambu Lab A1", "Bambu Lab X1 Carbon"] {
            let paths = parse(
                &format!(
                    "M83\nG1 E-1\nT0\nG1 X330 Y50 Z0.2\n{LAYER}G1 X310 E1\nG1 X300 E1\nT1\nG1 X330 Y50 Z0.2\nG1 X310 E1\nG1 X300 E1\nT0\nG1 X300 Y50 Z0.2\nG1 X290 E1\n"
                ),
                model,
            );
            let deposits = &paths.coverage["deposition"];
            assert_eq!(deposits["candidates"], 5, "{model}");
            assert_eq!(deposits["planned"], 3);
            assert_eq!(deposits["first_planned_skip"]["source_line"], 11);
            assert!(!paths.planned_complete);
        }
    }

    #[test]
    fn arc_radius_tolerance_includes_rounded_boundary_only() {
        for (x, valid) in [("0.995", true), ("0.994999999", false)] {
            let paths = parse(
                &format!("{LAYER}G1 X21 Y20\nG2 X{x} Y20 I-10 J0 E1\n"),
                "Bambu Lab H2D",
            );
            let arcs = &paths.coverage["arc_analysis"];
            assert_eq!(arcs["planned"], u64::from(valid));
            assert_eq!(arcs["radius_mismatches"], u64::from(!valid));
        }
    }

    #[test]
    fn nested_retraction_preserves_the_outer_entry_balance() {
        let paths = parse(
            &format!("M83\nM622 J1\nM622 J2\nG1 E-1\nM623\nG1 E1\nM623\n{LAYER}G1 X10 E0.2\n"),
            "Bambu Lab H2D",
        );
        assert!(paths.planned_complete);
        assert_eq!(paths.coverage["deposition_features"]["part"]["planned"], 1);
    }

    #[test]
    fn uneven_repayments_keep_the_original_scale_until_the_debt_is_clear() {
        for (payment, deposits) in [("0.0001", false), ("0.000100000001", true)] {
            let paths = parse(
                &format!(
                    "M83\nT0\nG1 X310 Y50 Z0.2\n{LAYER}G1 E-1\nG1 E0.9999\nG1 X330 E{payment}\nG1 X300 E0.00000000000000001\n"
                ),
                "Bambu Lab H2D",
            );
            let moves = paths.planned_moves().unwrap();
            assert_eq!(moves[0].travel, !deposits, "{payment}");
            assert!(!moves[1].travel);
            assert_eq!(
                paths.coverage["deposition"]["planned"],
                1 + u64::from(deposits)
            );
        }
    }

    #[test]
    fn split_repayment_ignores_only_floating_point_residue() {
        for balance in ["G1 E-0.3\nG1 E0.1\nG1 E0.2", "G1 E-0.1\nG1 E-0.2\nG1 E0.3"] {
            let paths = parse(
                &format!("{LAYER}{balance}\nG1 X10 E0.00000000000000001\n"),
                "Bambu Lab A1",
            );
            assert!(paths.planned_complete, "{balance}");
            assert_eq!(paths.coverage["deposition"]["candidates"], 1);
            assert_eq!(paths.coverage["deposition"]["planned"], 1);
        }
        let paths = parse(
            &format!("{LAYER}G1 E-0.3\nG1 E0.300000000001\n"),
            "Bambu Lab A1",
        );
        assert!(!paths.planned_complete);
        assert_eq!(paths.coverage["deposition"]["skipped"], 1);
    }

    #[test]
    fn conditional_retraction_is_uncertain_only_for_the_affected_slot() {
        let paths = parse(
            &format!(
                "{LAYER}T0\nG1 E-1\nM622 J1\nG1 E1\nM623\nG92 E0\nG1 X5 Y5 Z1\nG1 X20 E1\nT1\nG1 X5 Y5 Z1\nG1 X30 E1\n"
            ),
            "Bambu Lab H2D",
        );
        let planned = paths.planned_moves().unwrap();
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].material, Some(1));
        assert_eq!(planned[0].to_mm, [30., 5., 1.]);
        assert!(!paths.planned_complete);
    }

    #[test]
    fn startup_calibration_preserves_only_nominal_material_and_paths() {
        for model in ["Bambu Lab A1", "Bambu Lab X1 Carbon", "Bambu Lab H2D"] {
            let paths = parse(
                &format!(
                    "M1002 judge_flag build_plate_detect_flag\nM622 S1\nM972 S19 P0 C0\nM623\nM620.1 X1\nM620.10 A0\nM620 S1A H-1\n  T1 H-1\nM621 S1A\nT1000\nM620 Q1\n{LAYER}M991 S0 P0\nG1 X10 Y10 Z0.2\nM624 AQAAAAAAAAA=\nG1 X20 E1\nM625\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n"
                ),
                model,
            );
            assert!(paths.complete && paths.planned_complete, "{model}");
            assert!(paths.definite_moves().is_empty());
            let planned = paths.planned_moves().unwrap();
            assert_eq!(planned.len(), 3);
            assert!(planned.iter().all(|m| m.material == Some(1)));
            assert_eq!(paths.coverage["deposition"]["planned"], 2);
            assert_eq!(paths.coverage["deposition"]["definite"], 0);
            assert_eq!(paths.coverage["features"]["prime_tower"]["planned"], 2);
            assert!(
                paths
                    .unresolved
                    .contains("unsupported_firmware_toolchange_motion")
            );
        }
    }

    #[test]
    fn optional_startup_retraction_does_not_discard_a_later_print() {
        let paths = parse(
            &format!("M83\nM622 J1\nG1 E-0.8\nM623\nG92 E0\nG1 X10 E0.8\n{LAYER}G1 X20 E0.2\n"),
            "Bambu Lab X1 Carbon",
        );
        assert_eq!(paths.definite_moves().len(), 1);
        assert_eq!(paths.definite_moves()[0].from_mm, [10., 0., 0.]);
        assert_eq!(paths.definite_moves()[0].to_mm, [20., 0., 0.]);
    }

    #[test]
    fn ending_timelapse_preserves_completed_deposition_checks() {
        for model in ["Bambu Lab A1", "Bambu Lab X1 Carbon", "Bambu Lab H2D"] {
            let paths = parse(
                &format!("{LAYER}M991 S0 P0\nG1 X10 E1\nM991 S0 P-1 ; end timelapse at safe pos\n"),
                model,
            );
            assert!(paths.planned_complete);
            assert_eq!(paths.definite_moves().len(), 1);
            assert!(paths.unresolved.contains("unsupported_timelapse_motion"));
        }
    }

    #[test]
    fn oriented_semicircles_bound_error_and_preserve_linear_evidence() {
        for (opcode, y) in [("G2", 5.), ("G03", -5.)] {
            for centre in ["I5 J0", "R5"] {
                let paths = parse(
                    &format!("{LAYER}G1 X1 E1\n{opcode} X11 {centre} E1\nG1 Y2 E1\n"),
                    "Bambu Lab X1 Carbon",
                );
                assert!(paths.planned_complete && paths.planned_motion_complete);
                assert_eq!(paths.coverage["arcs"], 1);
                assert_eq!(paths.coverage["arc_analysis"]["planned"], 1);
                assert_eq!(paths.coverage["deposition"]["candidates"], 3);
                assert_eq!(paths.coverage["deposition"]["planned"], 3);
                assert_eq!(paths.coverage["deposition"]["definite"], 2);
                assert_eq!(paths.definite_moves().len(), 2);
                let plan = paths.planned_moves().unwrap();
                assert_eq!(paths.coverage["arc_analysis"]["segments"], plan.len() - 2);
                assert!(plan.iter().any(|step| step.to_mm == [6., y, 0.]));
                assert!(
                    plan.windows(2)
                        .all(|steps| steps[0].to_mm == steps[1].from_mm)
                );
                for step in &plan[1..plan.len() - 1] {
                    assert_eq!(step.source_line, 8);
                    assert!(step.to_mm[1] * y >= 0.);
                    let x = (step.from_mm[0] + step.to_mm[0]) / 2. - 6.;
                    let y = (step.from_mm[1] + step.to_mm[1]) / 2.;
                    assert!((5. - x.hypot(y)).abs() <= step.arc_error_mm.unwrap());
                }
            }
        }
    }

    #[test]
    fn full_helical_turn_uses_cardinal_extrema_and_monotonic_z() {
        let paths = parse(
            &format!("{LAYER}G91\nG3 I1 Z4 P1 F60000\n"),
            "Bambu Lab H2D",
        );
        let plan = paths.planned_moves().unwrap();
        assert!(plan.iter().all(|m| m.travel && m.from_mm[2] < m.to_mm[2]));
        for point in [[1., -1., 1.], [2., 0., 2.], [1., 1., 3.], [0., 0., 4.]] {
            assert!(plan.iter().any(|m| m.to_mm == point));
        }
        assert_eq!(paths.coverage["deposition"]["candidates"], 0);
        assert_eq!(paths.coverage["arc_analysis"]["planned"], 1);
    }

    #[test]
    fn signed_radius_selects_minor_or_major_and_partial_paths_stay_unresolved() {
        for (r, middle) in [("1", false), ("-1", true)] {
            let paths = parse(&format!("{LAYER}G3 X1 Y1 R{r} E1\n"), "Bambu Lab A1");
            let plan = paths.planned_moves().unwrap();
            assert_eq!(plan.iter().any(|m| m.to_mm[0] > 1.5), middle);
        }
        for (body, category) in [
            ("G3 X10 I5.002 E1", "planned"),
            ("G3 X10 I5.003 E1", "invalid"),
            ("G2 X10 R1 E1", "invalid"),
            ("G2 X10 I5 R5 E1", "unsupported"),
            ("G90.1\nG2 X10 I5 E1", "unsupported"),
            ("G18\nG2 X10 I5 E1", "unsupported"),
            ("G2 X10 I5 P2 E1", "unsupported"),
            ("M622 J1\nG2 X10 I5 E1\nM623", "uncertain"),
        ] {
            let paths = parse(&format!("{LAYER}{body}\n"), "Bambu Lab H2D");
            assert_eq!(paths.coverage["arc_analysis"][category], 1, "{body}");
            assert_eq!(paths.planned_complete, category == "planned");
            assert!(paths.definite_moves().is_empty());
        }
    }

    #[test]
    fn stationary_deposition_leaves_a_gap_without_creating_a_path() {
        for stationary in ["G1 E1", "G1 X0 Y0 Z0 E1"] {
            let paths = parse(
                &format!("{LAYER}G1 E-1\nG1 E1\n{stationary}\nG1 X10 E1\n"),
                "Bambu Lab A1",
            );
            assert!(!paths.planned_complete);
            assert_eq!(paths.definite_moves().len(), 1);
            assert_eq!(paths.coverage["linear"]["candidates"], 1);
            let counts = &paths.coverage["deposition"];
            assert_eq!(counts, &paths.coverage["deposition_features"]["part"]);
            assert_eq!(counts["candidates"], 2);
            assert_eq!(counts["planned"], 1);
            assert_eq!(counts["skipped"], 1);
            assert_eq!(
                counts["first_planned_skip"],
                serde_json::json!({"source_line":9, "layer":1, "reason":"stationary_extrusion_not_checked"})
            );
        }
    }

    #[test]
    fn a_zero_radius_at_either_endpoint_still_reports_the_mismatch() {
        for offset in [0, 2] {
            let paths = parse(
                &format!("{LAYER}G1 X10 Y10\n; FEATURE: Prime tower\nG2 X12 Y10 I{offset} J0 E1\n"),
                "Bambu Lab H2D",
            );
            let arcs = &paths.coverage["arc_analysis"];
            assert_eq!(arcs["invalid"], 1);
            assert_eq!(arcs["segments"], 0);
            assert_eq!(arcs["radius_mismatches"], 1);
            assert_eq!(arcs["prime_tower_radius_mismatches"], 1);
            assert_eq!(
                arcs["first_prime_tower_radius_mismatch"],
                serde_json::json!({"source_line":9,"layer":1,"command":"G2",
                    "reason":"invalid_arc_radius_mismatch","radius_mismatch_mm":2.0})
            );
            assert!(!paths.planned_complete);
        }
    }

    #[test]
    fn reports_only_the_first_radius_mismatch_per_scope() {
        let paths = parse(
            &format!(
                "{LAYER}G2 X0 I0 E1\nG02 X4 I1 E1\n; FEATURE: Prime tower\n\
                 G03 X9 I1 E1 ; private comment\nG2 X15 I2 E1\n"
            ),
            "Bambu Lab H2D",
        );
        let arcs = &paths.coverage["arc_analysis"];
        assert_eq!(arcs["invalid"], 4);
        assert_eq!(arcs["first_invalid"]["reason"], "invalid_arc_radius");
        assert_eq!(arcs["radius_mismatches"], 3);
        assert_eq!(arcs["first_radius_mismatch"]["command"], "G2");
        assert_eq!(arcs["first_radius_mismatch"]["source_line"], 8);
        assert_eq!(arcs["prime_tower_radius_mismatches"], 2);
        assert_eq!(
            arcs["first_prime_tower_radius_mismatch"],
            serde_json::json!({"command":"G3", "source_line":10, "layer":1,
                "reason":"invalid_arc_radius_mismatch", "radius_mismatch_mm":3.0})
        );
        assert!(!arcs.to_string().contains("private comment"));
    }

    #[test]
    fn skipped_tower_arcs_never_become_chords_or_hide_the_next_endpoint() {
        for layer in [LAYER, "G90\nM83\n; LINE_WIDTH: 0.4\n; LAYER_HEIGHT: 0.2\n"] {
            let paths = parse(
                &format!(
                    "{layer}; FEATURE: Prime tower\nG2 X10 Y10 I9 E1\nG3 I1 P2 E1\nG1 X12 E1\n"
                ),
                "Bambu Lab H2D",
            );
            assert!(paths.definite_moves().is_empty());
            let plan = paths.planned_moves().unwrap();
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].from_mm, [10., 10., 0.]);
            assert_eq!(paths.coverage["arcs"], 2);
            assert_eq!(paths.coverage["arc_features"]["prime_tower"], 2);
            let tower = &paths.coverage["deposition_features"]["prime_tower"];
            assert_eq!(tower["candidates"], 3);
            assert_eq!(tower["planned"], 1);
            assert_eq!(
                tower["first_planned_skip"]["reason"],
                "invalid_arc_radius_mismatch"
            );
            assert!(!paths.planned_motion_complete && !paths.planned_complete);
        }
    }

    #[test]
    fn uncertain_tool_retraction_is_not_erased_by_tool_selection() {
        let paths = parse(
            &format!("{LAYER}T0\nM622 J2\nT1\nM623\nG1 E-1\nT0\nG1 X5 Y5 Z1\nG1 X20 E1\n"),
            "Bambu Lab H2D",
        );
        assert!(paths.definite_moves().is_empty());
        assert!(paths.planned_moves().is_none());
        assert!(!paths.planned_complete);
    }

    #[test]
    fn nominal_motion_recovery_requires_a_supported_printer() {
        let paths = parse(
            &format!("M991 S0 P0\n{LAYER}G1 X1 Y2 Z3\nG1 X10 E1\n"),
            "Other",
        );
        assert!(paths.definite_moves().is_empty());
        assert!(paths.planned_moves().is_none());
        assert!(!paths.planned_complete);
    }
}
