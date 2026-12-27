use super::{SliceHandle, invalid, processing::ProcessingLimit, slice_error};
use crate::error::ToolError;
use image::{Rgb, RgbImage};
use printable_geom::print_collision::MAX_PRINT_COORDINATE_MM;
use printable_workspace::ManagedScratch;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    path::Path,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewParams {
    pub slice: SliceHandle,
    /// Exact G-code filename from the completed slice's artifacts.
    pub toolpath: String,
    /// One-based inclusive layer range. A narrow range gives the clearest image.
    pub first_layer: u32,
    pub last_layer: u32,
    #[serde(default)]
    pub features: Vec<String>,
    pub material: Option<usize>,
    #[serde(default)]
    pub include_travel: bool,
    /// Orthographic view in degrees. Omit for top XY.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera: Option<ReviewCamera>,
    /// Write selected XYZ moves to segment_file for Blender Python.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub export_segments: bool,
    #[serde(default = "default_size")]
    pub size: u32,
    /// Positive caller-selected processing budget; defaults to thirty seconds.
    #[serde(default = "default_review_timeout")]
    pub timeout_seconds: u64,
}
fn default_review_timeout() -> u64 {
    30
}
fn default_size() -> u32 {
    768
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewCamera {
    /// From -Y toward +X.
    azimuth: f64,
    /// Degrees above the bed, -90 to 90.
    elevation: f64,
    #[serde(default)]
    coloring: Coloring,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Coloring {
    #[default]
    Feature,
    Filament,
}

impl ReviewCamera {
    pub(super) fn request(&self, size: u32) -> Result<Value, ToolError> {
        if !self.azimuth.is_finite() || !(-90.0..=90.0).contains(&self.elevation) {
            return Err(invalid(
                "review needs finite azimuth and elevation within -90 to 90 degrees",
            ));
        }
        // Orca takes a world-to-camera quaternion. Its identity looks down the Z axis.
        let (sx, cx) = ((self.elevation - 90.).to_radians() / 2.).sin_cos();
        let (sz, cz) = (-self.azimuth.to_radians() / 2.).sin_cos();
        let camera = super::capture::Camera {
            orientation: Some([cx * cz, sx * cz, -sx * sz, cx * sz]),
            ..Default::default()
        };
        Ok(
            json!({"format_version":1,"plates":[],"objects":[],"camera":camera,"width":size,"height":size,
            "visibility":{"beds":false,"plate_identifiers":false,"prime_towers":false},
            "select_lines":true,"coloring":self.coloring}),
        )
    }
}

#[derive(Clone, Serialize)]
struct Segment {
    layer: u32,
    from: [f64; 3],
    to: [f64; 3],
    feature: String,
    material: usize,
    travel: bool,
}

struct Parser {
    limit: Option<ProcessingLimit>,
    position: [f64; 4],
    coordinate_offset: [f64; 3],
    relative: bool,
    relative_e: bool,
    layer: u32,
    feature: String,
    material: usize,
    layer_count: u32,
    segments: Vec<Segment>,
    lengths: BTreeMap<String, f64>,
    estimated_time: Option<String>,
    estimated_filament: Option<String>,
    preflight: Option<PreflightCapture>,
}

#[derive(Default)]
struct PreflightCapture {
    moves: Vec<printable_geom::print_collision::PlannedMove>,
    unresolved: BTreeSet<String>,
    width: Option<f64>,
    height: Option<f64>,
    source_line: u64,
    object: Option<String>,
    known_position: [bool; 3],
    unknown_origin: [bool; 3],
    segment_known: bool,
    known_extrusion: bool,
    uncertain_extrusion: BTreeSet<usize>,
    retracted_mm: BTreeMap<usize, f64>,
    conditional_state_unknown: bool,
}

pub(super) struct ParsedPaths {
    pub moves: Vec<printable_geom::print_collision::PlannedMove>,
    pub unresolved: BTreeSet<String>,
    pub complete: bool,
}

pub(super) fn native_bambu_total_time(line: &str) -> Option<&str> {
    let body = line.strip_prefix("; model printing time:")?;
    let (model, total) = body.split_once("; total estimated time:")?;
    let total = total.trim();
    (!model.trim().is_empty() && !total.is_empty()).then_some(total)
}

impl Parser {
    fn new() -> Self {
        Self {
            limit: None,
            position: [0.; 4],
            coordinate_offset: [0.; 3],
            relative: false,
            relative_e: false,
            layer: 0,
            feature: "unknown".into(),
            material: 0,
            layer_count: 0,
            segments: Vec::new(),
            lengths: BTreeMap::new(),
            estimated_time: None,
            estimated_filament: None,
            preflight: None,
        }
    }
    fn line(&mut self, text: &str, request: &ReviewParams) -> Result<(), ToolError> {
        let trimmed = text.trim();
        if let Some(capture) = &mut self.preflight {
            capture.source_line += 1;
            for (markers, target) in [
                (["; LINE_WIDTH:", ";WIDTH:"], &mut capture.width),
                (["; LAYER_HEIGHT:", ";HEIGHT:"], &mut capture.height),
            ] {
                for marker in markers {
                    if let Some(value) = trimmed.strip_prefix(marker) {
                        *target =
                            value.trim().parse::<f64>().ok().filter(|v| {
                                v.is_finite() && *v > 0. && *v <= MAX_PRINT_COORDINATE_MM
                            });
                    }
                }
            }
            if let Some(id) = trimmed.strip_prefix("; start printing object, unique label id: ") {
                capture.object = id.parse::<u64>().ok().map(|id| format!("label:{id}"));
            } else if trimmed.starts_with("; printing object ") {
                capture.object = trimmed.rsplit_once(" id:").and_then(|(_, suffix)| {
                    let (id, copy) = suffix.split_once(" copy ")?;
                    Some(format!(
                        "id:{}:copy:{}",
                        id.parse::<u64>().ok()?,
                        copy.parse::<u64>().ok()?
                    ))
                });
            } else if trimmed.starts_with("; stop printing object ")
                || trimmed == "; WIPE_TOWER_START"
            {
                capture.object = None;
            }
        }
        if trimmed == "; CHANGE_LAYER" || trimmed == ";LAYER_CHANGE" {
            self.layer += 1;
            self.layer_count = self.layer;
        }
        for marker in ["; FEATURE:", ";TYPE:"] {
            if let Some(feature) = trimmed.strip_prefix(marker) {
                self.feature = feature.trim().chars().take(128).collect();
            }
        }
        if let Some(value) = trimmed.strip_prefix("; estimated printing time (normal mode) =") {
            self.estimated_time = Some(value.trim().chars().take(128).collect());
        } else if self.estimated_time.is_none()
            && let Some(value) = native_bambu_total_time(trimmed)
        {
            // The pinned Bambu writer emits normal time before optional additional modes.
            self.estimated_time = Some(value.chars().take(128).collect());
        }
        if let Some(value) = trimmed.strip_prefix("; filament used [g] =") {
            self.estimated_filament = Some(value.trim().chars().take(128).collect());
        }
        let code = trimmed.split(';').next().unwrap_or("");
        let mut words = code.split_ascii_whitespace();
        let Some(command) = words.next() else {
            return Ok(());
        };
        match command {
            "G90" => self.relative = false,
            "G91" => self.relative = true,
            "M82" => self.relative_e = false,
            "M83" => self.relative_e = true,
            "M622" if self.preflight.is_some() => {
                let capture = self.preflight.as_mut().expect("preflight parser");
                capture.conditional_state_unknown = true;
                capture.known_position = [false; 3];
                capture
                    .unresolved
                    .insert("unsupported_conditional_firmware_motion".into());
            }
            "M623" if self.preflight.is_some() => {
                let capture = self.preflight.as_mut().expect("preflight parser");
                capture.conditional_state_unknown = true;
                capture.known_position = [false; 3];
                capture
                    .unresolved
                    .insert("unsupported_conditional_firmware_motion".into());
            }
            "M620" | "M621" | "M600" | "M701" | "M702" if self.preflight.is_some() => {
                let capture = self.preflight.as_mut().expect("preflight parser");
                capture.known_position = [false; 3];
                capture
                    .unresolved
                    .insert("unsupported_firmware_toolchange_motion".into());
            }
            "G28" if self.preflight.is_some() => {
                let axes = words
                    .filter_map(|word| word.as_bytes().first().copied())
                    .collect::<Vec<_>>();
                let capture = self.preflight.as_mut().expect("preflight parser");
                for (i, axis) in b"XYZ".iter().enumerate() {
                    if axes.is_empty() || axes.contains(axis) {
                        capture.known_position[i] = false;
                        capture.unknown_origin[i] = false;
                        self.coordinate_offset[i] = 0.;
                    }
                }
                capture
                    .unresolved
                    .insert("homing_motion_not_simulated".into());
            }
            "G20" => {
                return Err(slice_error(
                    "inch G-code is unsupported for toolpath review",
                ));
            }
            "G18" | "G19" => {
                return Err(slice_error(
                    "non-XY arc planes are unsupported for toolpath review",
                ));
            }
            _ if command.starts_with('T') => {
                self.material = command[1..]
                    .parse::<usize>()
                    .map_err(|_| slice_error("tool index exceeds the supported integer range"))?;
                if let Some(capture) = &mut self.preflight {
                    capture.known_extrusion = false;
                    capture.known_position = [false; 3];
                    capture
                        .unresolved
                        .insert("unsupported_firmware_toolchange_motion".into());
                }
            }
            "G0" | "G00" | "G1" | "G01" | "G2" | "G02" | "G3" | "G03" | "G92" => {
                let mut values = BTreeMap::new();
                for word in words {
                    if word.len() < 2 {
                        continue;
                    }
                    let axis = word.as_bytes()[0];
                    if !b"XYZEIJR".contains(&axis) {
                        continue;
                    }
                    let value = word[1..]
                        .parse::<f64>()
                        .map_err(|_| slice_error("invalid numeric toolpath coordinate"))?;
                    if !value.is_finite() || value.abs() > MAX_PRINT_COORDINATE_MM {
                        return Err(slice_error(
                            "toolpath coordinate is outside the review range",
                        ));
                    }
                    values.insert(axis, value);
                }
                let before = self.position;
                let before_known = self
                    .preflight
                    .as_ref()
                    .is_some_and(|c| c.known_position.iter().all(|v| *v));
                for (index, axis) in b"XYZE".iter().enumerate() {
                    if let Some(value) = values.get(axis) {
                        if let Some(capture) = &mut self.preflight
                            && index < 3
                        {
                            if command == "G92" {
                                if !capture.known_position[index] {
                                    capture.unknown_origin[index] = true;
                                    capture.unresolved.insert(
                                        "coordinate_reset_without_known_physical_origin".into(),
                                    );
                                }
                            } else if !self.relative {
                                capture.known_position[index] = !capture.unknown_origin[index];
                            }
                        }
                        if command == "G92" {
                            if index == 3 {
                                self.position[index] = *value;
                                if let Some(capture) = &mut self.preflight {
                                    capture.known_extrusion = true;
                                }
                            } else {
                                self.coordinate_offset[index] = before[index] - value;
                            }
                            continue;
                        }
                        self.position[index] = if if index == 3 {
                            self.relative_e
                        } else {
                            self.relative
                        } {
                            before[index] + value
                        } else {
                            value + self.coordinate_offset.get(index).copied().unwrap_or(0.)
                        };
                    }
                }
                if command == "G92" {
                    return Ok(());
                }
                let mut travel = self.position[3] <= before[3];
                if let Some(capture) = &mut self.preflight {
                    let delta = self.position[3] - before[3];
                    let debt = capture.retracted_mm.entry(self.material).or_default();
                    if !self.relative_e && values.contains_key(&b'E') && !capture.known_extrusion {
                        capture
                            .unresolved
                            .insert("absolute_extrusion_origin_unknown".into());
                        capture.uncertain_extrusion.insert(self.material);
                        travel = true;
                    } else if delta < 0. {
                        *debt -= delta;
                    } else {
                        let restored = delta.min(*debt);
                        *debt -= restored;
                        travel = delta - restored <= 0.;
                    }
                    if !self.relative_e && values.contains_key(&b'E') {
                        capture.known_extrusion = true;
                    }
                    // A later coordinate reset establishes E's numerical origin,
                    // not the physical retraction debt of an ambiguous move.
                    if capture.uncertain_extrusion.contains(&self.material) {
                        travel = true;
                    }
                }
                let from = [before[0], before[1], before[2]];
                let to = [self.position[0], self.position[1], self.position[2]];
                let arc = matches!(command, "G2" | "G02" | "G3" | "G03");
                if let Some(capture) = &mut self.preflight {
                    capture.segment_known =
                        before_known && capture.known_position.iter().all(|v| *v);
                    if arc {
                        capture
                            .unresolved
                            .insert("arc_clearance_not_checked".into());
                        return Ok(());
                    }
                }
                if arc {
                    if values.contains_key(&b'R')
                        || (!values.contains_key(&b'I') && !values.contains_key(&b'J'))
                    {
                        return Err(slice_error(
                            "toolpath review requires XY arcs expressed using I/J centers",
                        ));
                    }
                    let center = [
                        from[0] + values.get(&b'I').copied().unwrap_or(0.),
                        from[1] + values.get(&b'J').copied().unwrap_or(0.),
                    ];
                    let radius = (from[0] - center[0]).hypot(from[1] - center[1]);
                    let end_radius = (to[0] - center[0]).hypot(to[1] - center[1]);
                    if radius == 0. || (radius - end_radius).abs() > 0.1 {
                        return Err(slice_error("arc geometry is inconsistent"));
                    }
                    if !self.selected(travel, request) {
                        return Ok(());
                    }
                    let start = (from[1] - center[1]).atan2(from[0] - center[0]);
                    let end = (to[1] - center[1]).atan2(to[0] - center[0]);
                    let ccw = matches!(command, "G3" | "G03");
                    let mut sweep = if ccw {
                        (end - start).rem_euclid(std::f64::consts::TAU)
                    } else {
                        -(start - end).rem_euclid(std::f64::consts::TAU)
                    };
                    if sweep.abs() < 1e-9 {
                        sweep = if ccw {
                            std::f64::consts::TAU
                        } else {
                            -std::f64::consts::TAU
                        };
                    }
                    let steps = (radius * sweep.abs() / 0.2).ceil().max(1.) as usize;
                    let mut previous = from;
                    for step in 1..=steps {
                        if let Some(limit) = &self.limit {
                            limit.check()?;
                        }
                        let fraction = step as f64 / steps as f64;
                        let angle = start + sweep * fraction;
                        let next = if step == steps {
                            to
                        } else {
                            [
                                center[0] + radius * angle.cos(),
                                center[1] + radius * angle.sin(),
                                from[2] + (to[2] - from[2]) * fraction,
                            ]
                        };
                        self.segment(previous, next, travel, request)?;
                        previous = next;
                    }
                } else {
                    self.segment(from, to, travel, request)?;
                }
            }
            _ => {
                if let Some(capture) = &mut self.preflight {
                    let numeric_opcode = command
                        .as_bytes()
                        .first()
                        .is_some_and(|family| b"GM".contains(family))
                        && command.bytes().filter(|byte| *byte == b'.').count() <= 1
                        && command[1..].split('.').all(|part| {
                            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                        });
                    let named_firmware_command = !numeric_opcode;
                    let unsupported_m = command.starts_with('M')
                        && !matches!(
                            command,
                            "M73"
                                | "M104"
                                | "M105"
                                | "M106"
                                | "M107"
                                | "M109"
                                | "M114"
                                | "M117"
                                | "M118"
                                | "M140"
                                | "M141"
                                | "M190"
                                | "M191"
                                | "M201"
                                | "M203"
                                | "M204"
                                | "M205"
                                | "M220"
                                | "M221"
                                | "M400"
                                | "M900"
                        );
                    let unsupported_g = command.starts_with('G')
                        && !matches!(command, "G4" | "G04" | "G17" | "G21");
                    let coordinate_change = matches!(
                        command,
                        "G10"
                            | "G50"
                            | "G51"
                            | "G52"
                            | "G54"
                            | "G55"
                            | "G56"
                            | "G57"
                            | "G58"
                            | "G59"
                            | "G68"
                            | "G69"
                            | "G92.1"
                            | "M206"
                            | "M218"
                            | "M290"
                            | "M428"
                            | "M665"
                            | "M666"
                            | "M851"
                    );
                    if unsupported_g || unsupported_m || coordinate_change || named_firmware_command
                    {
                        capture.known_position = [false; 3];
                        if self.layer > 0
                            || unsupported_m
                            || coordinate_change
                            || named_firmware_command
                        {
                            capture.unknown_origin = [true; 3];
                        }
                        capture.unresolved.insert(format!(
                            "unsupported_coordinate_or_motion_command:{command}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn selected(&self, travel: bool, request: &ReviewParams) -> bool {
        self.layer >= request.first_layer
            && self.layer <= request.last_layer
            && (!travel || request.include_travel)
            && request
                .material
                .is_none_or(|material| material == self.material)
            && (request.features.is_empty() || request.features.contains(&self.feature))
    }

    fn segment(
        &mut self,
        from: [f64; 3],
        to: [f64; 3],
        travel: bool,
        request: &ReviewParams,
    ) -> Result<(), ToolError> {
        if self.preflight.is_none() && !self.selected(travel, request) {
            return Ok(());
        }
        if let Some(capture) = &mut self.preflight {
            use printable_geom::print_collision::{PathRole, PlannedMove};
            // A firmware branch may change motion, tool or extrusion state.
            // Later explicit XYZ alone cannot restore its deposition history.
            if capture.conditional_state_unknown {
                capture
                    .unresolved
                    .insert("unsupported_conditional_firmware_motion".into());
                return Ok(());
            }
            if !capture.segment_known {
                capture
                    .unresolved
                    .insert("motion_without_known_xyz_origin".into());
                return Ok(());
            }
            if from == to {
                if !travel {
                    capture
                        .unresolved
                        .insert("stationary_extrusion_not_checked".into());
                }
                return Ok(());
            }
            let role = match self.feature.as_str() {
                "Prime tower" | "Wipe tower" => PathRole::PrimeTower,
                "Support" | "Support interface" | "Support transition" => PathRole::Support,
                "Skirt" | "Skirt/Brim" | "Brim" => PathRole::Brim,
                "Inner wall"
                | "Outer wall"
                | "Overhang wall"
                | "Sparse infill"
                | "Internal solid infill"
                | "Top surface"
                | "Bottom surface"
                | "Ironing"
                | "Bridge"
                | "Internal Bridge"
                | "Gap infill" => PathRole::Part,
                _ => PathRole::Other,
            };
            if role == PathRole::Other && !travel {
                capture
                    .unresolved
                    .insert("custom_or_unclassified_motion_not_checked".into());
                return Ok(());
            }
            capture.moves.push(PlannedMove {
                from_mm: from,
                to_mm: to,
                source_line: capture.source_line,
                layer: self.layer,
                object: if role == PathRole::PrimeTower {
                    None
                } else {
                    capture.object.clone()
                },
                role,
                material: self.material,
                travel,
                width_mm: capture.width,
                height_mm: capture.height,
            });
            return Ok(());
        }
        if from == to {
            return Ok(());
        }
        let length = (0..3)
            .map(|i| (to[i] - from[i]).powi(2))
            .sum::<f64>()
            .sqrt();
        *self
            .lengths
            .entry(if travel {
                "travel".into()
            } else {
                self.feature.clone()
            })
            .or_default() += length;
        self.segments.push(Segment {
            layer: self.layer,
            from,
            to,
            feature: self.feature.clone(),
            material: self.material,
            travel,
        });
        Ok(())
    }
}

/// Parse the same explicit coordinate modes as the preview, retaining a valid
/// prefix and an unresolved reason when later motion cannot be interpreted.
pub(super) fn parse_for_preflight(
    source: &Path,
    deadline: Instant,
    cancel: &CancellationToken,
    initial_position: Option<[f64; 3]>,
) -> Result<ParsedPaths, ToolError> {
    let request = ReviewParams {
        slice: SliceHandle {
            project_id: String::new(),
            output_dir: String::new(),
        },
        toolpath: String::new(),
        first_layer: 0,
        last_layer: u32::MAX,
        features: Vec::new(),
        material: None,
        include_travel: true,
        camera: None,
        export_segments: false,
        size: 1,
        timeout_seconds: 1,
    };
    let mut parser = Parser::new();
    parser.preflight = Some(PreflightCapture::default());
    if let Some(position) = initial_position {
        parser.position[..3].copy_from_slice(&position);
        parser
            .preflight
            .as_mut()
            .expect("preflight parser")
            .known_position = [true; 3];
    }
    parser.limit = Some(ProcessingLimit {
        deadline,
        cancellation: cancel.clone(),
        operation: "toolpath preflight",
    });
    let mut reader = BufReader::new(std::fs::File::open(source)?);
    let mut line = String::new();
    let mut complete = true;
    loop {
        if Instant::now() >= deadline || cancel.is_cancelled() {
            parser
                .preflight
                .as_mut()
                .expect("preflight parser")
                .unresolved
                .insert(
                    if cancel.is_cancelled() {
                        "analysis_cancelled"
                    } else {
                        "processing_deadline"
                    }
                    .into(),
                );
            complete = false;
            break;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                parser
                    .preflight
                    .as_mut()
                    .expect("preflight parser")
                    .unresolved
                    .insert(format!("toolpath_read_error:{error}"));
                complete = false;
                break;
            }
        }
        if let Err(error) = parser.line(&line, &request) {
            parser
                .preflight
                .as_mut()
                .expect("preflight parser")
                .unresolved
                .insert(error.to_string());
            complete = false;
            break;
        }
    }
    let capture = parser.preflight.expect("preflight parser");
    Ok(ParsedPaths {
        moves: capture.moves,
        unresolved: capture.unresolved,
        complete,
    })
}

pub(super) fn processing_limit(request: &ReviewParams) -> Result<ProcessingLimit, ToolError> {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(request.timeout_seconds))
        .filter(|_| request.timeout_seconds > 0)
        .ok_or_else(|| invalid("review timeout must be positive and runtime-representable"))?;
    Ok(ProcessingLimit {
        deadline,
        cancellation: CancellationToken::new(),
        operation: "toolpath review",
    })
}

pub(super) fn render_before(
    source: &Path,
    request: &ReviewParams,
    segments: Option<&ManagedScratch>,
    limit: &ProcessingLimit,
) -> Result<(Vec<u8>, Value), ToolError> {
    if request.first_layer == 0 || request.last_layer < request.first_layer || request.size == 0 {
        return Err(invalid(
            "review requires a one-based ordered layer range and a positive image size",
        ));
    }
    let mut selection = segments
        .filter(|_| request.camera.is_some())
        .map(|scratch| {
            scratch
                .create_file("source.lines")
                .map(|file| (scratch, file))
        })
        .transpose()?;
    let mut block = Vec::new();
    let mut parser = Parser::new();
    parser.limit = Some(limit.clone());
    let mut reader = BufReader::new(std::fs::File::open(source)?);
    let mut line = String::new();
    loop {
        limit.check()?;
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let before = parser.segments.len();
        parser.line(&line, request)?;
        if let Some((scratch, file)) = &mut selection {
            // Every physical line has one flag, including comments and sampled arcs.
            block.push(match parser.segments.get(before) {
                None => 0,
                Some(s) if s.travel => 2,
                Some(_) => 1,
            });
            if block.len() == 1024 * 1024 {
                write_block(scratch, file, &mut block, limit)?;
            }
        }
    }
    if let Some((scratch, file)) = &mut selection
        && !block.is_empty()
    {
        write_block(scratch, file, &mut block, limit)?;
    }
    if parser.segments.is_empty() {
        return Err(slice_error(
            "no toolpath segments match the selected layers, features and material",
        ));
    }
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for segment in &parser.segments {
        limit.check()?;
        for point in [segment.from, segment.to] {
            for i in 0..3 {
                min[i] = min[i].min(point[i]);
                max[i] = max[i].max(point[i]);
            }
        }
    }
    let mut evidence = json!({"kind":"actual_toolpath","units":"mm","layers":parser.layer_count,
        "selected_layers":[request.first_layer,request.last_layer],"segments":parser.segments.len(),"bounds_mm":{"min":min,"max":max},
        "path_length_mm_by_feature":parser.lengths,"estimates":{"time":parser.estimated_time,"filament_grams":parser.estimated_filament},
        "arc_sampling_max_path_mm":0.2,"physical_result":"not_observed"});
    if let Some(scratch) = segments.filter(|_| request.export_segments) {
        evidence["segment_sha256"] = json!(export_segments(scratch, &parser.segments, limit)?);
        limit.check()?;
    }
    if request.camera.is_some() {
        return Ok((Vec::new(), evidence));
    }
    let size = request.size;
    let edge = size.saturating_sub(1) as f64;
    let margin = (edge / 8.).min(16.);
    let scale = (edge - 2. * margin) / (max[0] - min[0]).max(max[1] - min[1]).max(0.01);
    let map = |point: [f64; 3]| {
        [
            (margin + (point[0] - min[0]) * scale).round() as i32,
            (edge - margin - (point[1] - min[1]) * scale).round() as i32,
        ]
    };
    let mut image = RgbImage::from_pixel(size, size, Rgb([20, 24, 30]));
    let palette = [
        [61, 174, 233],
        [255, 179, 71],
        [137, 218, 132],
        [215, 130, 233],
        [242, 112, 112],
        [99, 219, 207],
    ];
    let mut legend = BTreeMap::new();
    for segment in &parser.segments {
        limit.check()?;
        let key = if segment.travel {
            "travel".into()
        } else {
            format!("{} / material {}", segment.feature, segment.material)
        };
        let index = legend.len();
        let color = *legend.entry(key).or_insert(if segment.travel {
            [85, 90, 99]
        } else {
            palette[index % palette.len()]
        });
        draw_line(&mut image, map(segment.from), map(segment.to), Rgb(color));
    }
    let mut output = std::io::Cursor::new(Vec::new());
    limit.check()?;
    image
        .write_to(&mut output, image::ImageFormat::Png)
        .map_err(|_| slice_error("cannot encode toolpath review"))?;
    limit.check()?;
    evidence["projection"] = json!("top_xy");
    evidence["legend_rgb"] = json!(legend);
    Ok((output.into_inner(), evidence))
}

fn write_block(
    scratch: &ManagedScratch,
    file: &mut std::fs::File,
    block: &mut Vec<u8>,
    limit: &ProcessingLimit,
) -> Result<(), ToolError> {
    let _guard = scratch.admit_growth(block.len() as u64)?;
    limit.check()?;
    file.write_all(block)?;
    block.clear();
    Ok(())
}

fn export_segments(
    scratch: &ManagedScratch,
    segments: &[Segment],
    limit: &ProcessingLimit,
) -> Result<String, ToolError> {
    let mut file = scratch.create_file("segments.json")?;
    let mut digest = Sha256::new();
    let mut block = vec![b'['];
    for (index, segment) in segments.iter().enumerate() {
        limit.check()?;
        if index > 0 {
            block.push(b',');
        }
        serde_json::to_writer(&mut block, segment)?;
        if index + 1 == segments.len() {
            block.push(b']');
        } else if block.len() < 1024 * 1024 {
            continue;
        }
        digest.update(&block);
        write_block(scratch, &mut file, &mut block, limit)?;
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn draw_line(image: &mut RgbImage, from: [i32; 2], to: [i32; 2], color: Rgb<u8>) {
    let [mut x, mut y] = from;
    let dx = (to[0] - x).abs();
    let sx = if x < to[0] { 1 } else { -1 };
    let dy = -(to[1] - y).abs();
    let sy = if y < to[1] { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
            image.put_pixel(x as u32, y as u32, color);
        }
        if x == to[0] && y == to[1] {
            break;
        }
        let twice = 2 * error;
        if twice >= dy {
            error += dy;
            x += sx;
        }
        if twice <= dx {
            error += dx;
            y += sy;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review_request() -> ReviewParams {
        ReviewParams {
            slice: SliceHandle {
                project_id: "part".into(),
                output_dir: "slice".into(),
            },
            toolpath: "plate_1.gcode".into(),
            first_layer: 1,
            last_layer: 1,
            features: vec![],
            material: None,
            include_travel: false,
            camera: None,
            export_segments: false,
            size: 128,
            timeout_seconds: 30,
        }
    }

    #[test]
    fn native_time_headers_preserve_total_normal_mode_for_bambu_and_other_printers() {
        let request = review_request();
        for (header, expected) in [
            ("; estimated printing time (normal mode) = 1m 2s", "1m 2s"),
            (
                "; model printing time: 1m 46s; total estimated time: 2m 16s",
                "2m 16s",
            ),
        ] {
            let mut parser = Parser::new();
            parser.line(header, &request).unwrap();
            parser
                .line(
                    "; model printing time: 3m 0s; total estimated time: 3m 30s",
                    &request,
                )
                .unwrap();
            assert_eq!(parser.estimated_time.as_deref(), Some(expected));
        }
        assert_eq!(
            native_bambu_total_time("; model printing time: ; total estimated time: 2m"),
            None
        );
        assert_eq!(
            native_bambu_total_time("; model printing time: 1m; total estimated time: "),
            None
        );
    }

    #[test]
    fn xyz_coordinate_resets_preserve_physical_absolute_and_relative_motion() {
        let mut parser = Parser::new();
        let request = review_request();
        for line in [
            "; CHANGE_LAYER",
            "M83",
            "G1 X10 E1",
            "G92 X0",
            "G1 X10 E1",
            "G91",
            "G1 X5 E1",
            "G90",
            "G1 X20 E1",
            "G92 E0",
        ] {
            parser.line(line, &request).unwrap();
        }
        let positions: Vec<_> = parser
            .segments
            .iter()
            .map(|s| (s.from[0], s.to[0]))
            .collect();
        assert_eq!(positions, [(0., 10.), (10., 20.), (20., 25.), (25., 30.)]);
        assert_eq!(parser.position, [30., 0., 0., 0.]);
    }

    #[test]
    fn unselected_arcs_skip_interpolation_but_preserve_position_and_validation() {
        let request = review_request();
        let mut parser = Parser::new();
        parser.line("M83", &request).unwrap();
        // Unselected arcs update position without allocating interpolated segments.
        parser.line("G3 X20000 I10000 E1", &request).unwrap();
        assert!(parser.segments.is_empty());
        assert_eq!(parser.position[0], 20000.);
        parser.line("; CHANGE_LAYER", &request).unwrap();
        parser.line("G1 X20001 E1", &request).unwrap();
        assert_eq!(parser.segments[0].from[0], 20000.);
        assert_eq!(parser.segments[0].to[0], 20001.);
        assert!(parser.line("G3 X1 R10 E1", &request).is_err());
        for filter in ["feature", "material", "travel"] {
            let mut filtered = review_request();
            if filter == "feature" {
                filtered.features = vec!["other".into()];
            } else if filter == "material" {
                filtered.material = Some(1);
            }
            let mut parser = Parser::new();
            parser.line("; CHANGE_LAYER", &filtered).unwrap();
            parser.line("M83", &filtered).unwrap();
            let arc = if filter == "travel" {
                "G3 X20000 I10000"
            } else {
                "G3 X20000 I10000 E1"
            };
            parser.line(arc, &filtered).unwrap();
            assert!(parser.segments.is_empty());
        }
    }

    #[test]
    fn small_images_include_the_selected_toolpath() {
        use std::io::Write;
        let mut source = tempfile::NamedTempFile::new().unwrap();
        source
            .write_all(b"; CHANGE_LAYER\nM83\nG1 X10 E1\n")
            .unwrap();
        let mut request = review_request();
        for size in [1, 16, 32] {
            request.size = size;
            let (png, evidence) = render_before(
                source.path(),
                &request,
                None,
                &processing_limit(&request).unwrap(),
            )
            .unwrap();
            assert_eq!(evidence["projection"], "top_xy");
            let image = image::load_from_memory(&png).unwrap().to_rgb8();
            assert_eq!(image.dimensions(), (size, size));
            assert_eq!(evidence["segments"], 1);
            assert!(image.pixels().any(|pixel| pixel.0 != [20, 24, 30]));
        }
    }

    #[test]
    fn native_selection_tracks_source_lines_through_arcs_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = printable_workspace::Workspace::open(Some(dir.path()), None).unwrap();
        let scratch = workspace.scratch(0, "review").unwrap();
        let source = dir.path().join("source.gcode");
        std::fs::write(&source,b"; CHANGE_LAYER\nM83\n; FEATURE: Support\nG1 X10 E1\nG2 X0 I-5 J0 E1\nG1 Y2\nT1\nG1 X5 E1\n; CHANGE_LAYER\nG1 X6 E1").unwrap();
        let mut request = review_request();
        request.camera = Some(ReviewCamera {
            azimuth: 0.,
            elevation: 45.,
            coloring: Coloring::Feature,
        });
        request.include_travel = true;
        request.material = Some(0);
        request.features = vec!["Support".into()];
        render_before(
            &source,
            &request,
            Some(&scratch),
            &processing_limit(&request).unwrap(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(scratch.path().join("source.lines")).unwrap(),
            [0, 0, 0, 1, 1, 2, 0, 0, 0, 0]
        );
    }

    #[test]
    fn additional_material_slots_keep_their_selected_identity() {
        let mut request = review_request();
        request.material = Some(16);
        let mut parser = Parser::new();
        for line in ["; CHANGE_LAYER", "M83", "T16", "G1 X10 E1"] {
            parser.line(line, &request).unwrap();
        }
        assert_eq!(parser.segments.len(), 1);
        assert_eq!(parser.segments[0].material, 16);
        request.material = Some(65536);
        parser.line("T65536", &request).unwrap();
        parser.line("G1 X20 E1", &request).unwrap();
        assert_eq!(parser.segments[1].material, 65536);
        assert!(parser.line("T-1", &request).is_err());
    }

    #[test]
    fn selected_arcs_can_exceed_the_former_sample_limit() {
        let request = review_request();
        let mut parser = Parser::new();
        parser.line("; CHANGE_LAYER", &request).unwrap();
        parser.line("M83", &request).unwrap();
        parser.line("G3 X3000 I1500 E1", &request).unwrap();
        assert!(parser.segments.len() > 20000);
        let mut limit = processing_limit(&request).unwrap();
        parser.limit = Some(limit.clone());
        drop(limit.cancellation.clone().drop_guard());
        let error = parser.line("G3 X0 I-1500 E1", &request).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        limit = processing_limit(&request).unwrap();
        limit.deadline = Instant::now();
        parser.limit = Some(limit);
        let error = parser.line("G3 X0 I-1500 E1", &request).unwrap_err();
        assert!(error.to_string().contains("processing deadline"));
    }

    #[test]
    fn segment_export_stops_before_writing_past_budget_or_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = printable_workspace::Workspace::open(Some(dir.path()), None).unwrap();
        let scratch = workspace.scratch(0, "review").unwrap();
        let expired = workspace.scratch(0, "review").unwrap();
        let mut parser = Parser::new();
        for line in ["; CHANGE_LAYER", "M83", "G1 X10 E1"] {
            parser.line(line, &review_request()).unwrap();
        }
        let mut limit = processing_limit(&review_request()).unwrap();
        limit.deadline = Instant::now();
        let error = export_segments(&expired, &parser.segments, &limit).unwrap_err();
        assert!(error.to_string().contains("processing deadline"));
        workspace.configure_storage_budget(Some(1)).unwrap();
        limit.deadline = Instant::now() + Duration::from_secs(30);
        let error = export_segments(&scratch, &parser.segments, &limit).unwrap_err();
        assert_eq!(error.code(), "storage_budget_exceeded");
        for dir in [scratch, expired] {
            let file = dir.open_file("segments.json").unwrap();
            assert_eq!(file.metadata().unwrap().len(), 0);
        }
    }

    #[test]
    fn review_processing_deadline_is_enforced_without_sleeping() {
        let source = tempfile::NamedTempFile::new().unwrap();
        let mut limit = processing_limit(&review_request()).unwrap();
        limit.deadline = Instant::now();
        let error = render_before(source.path(), &review_request(), None, &limit).unwrap_err();
        assert!(error.to_string().contains("processing deadline"));
    }
    #[test]
    fn review_tracks_relative_extrusion_resets_arcs_layers_and_features() {
        let request = review_request();
        let mut parser = Parser::new();
        for line in [
            "G90",
            "M83",
            "G1 X0 Y0 Z0.2",
            "; CHANGE_LAYER",
            "; FEATURE: Outer wall",
            "G1 X10 E1",
            "G3 X0 Y10 I-10 J0 E1",
            "G92 E0",
            "; CHANGE_LAYER",
            "G1 X20 E1",
        ] {
            parser.line(line, &request).unwrap();
        }
        assert_eq!(parser.layer_count, 2);
        assert!((parser.lengths["Outer wall"] - (10. + 5. * std::f64::consts::PI)).abs() < 0.01);
        assert!(
            parser
                .segments
                .iter()
                .all(|s| s.to[0] <= 10. && s.to[1] <= 10.)
        );
    }
}
